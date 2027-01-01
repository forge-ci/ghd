"""#14: installed operational controls preserve shared cache custody."""

from __future__ import annotations

import http.server
import json
import shutil
import subprocess
import sys
import threading
import time
from collections.abc import Callable
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import pytest

from ghd.platforms import cli_binary_name, is_windows

ResourceCli = tuple[Callable[..., subprocess.CompletedProcess[str]], Path]


def test_cache_flush_and_redacted_inspection(resource_cli: ResourceCli) -> None:
    invoke, trace = resource_cli
    args = ("issue", "view", "42", "-R", "o/r", "--json", "title")
    first = invoke(*args)
    assert first.returncode == 0, first.stderr
    inspected = invoke("cache", "keys", native=True)
    assert inspected.returncode == 0, inspected.stderr
    keys = json.loads(inspected.stdout)
    assert keys["keys"]
    assert "resource-fixture-token" not in inspected.stdout
    assert "snapshot title" not in inspected.stdout
    flushed = invoke("cache", "flush", native=True)
    assert flushed.returncode == 0, flushed.stderr
    second = invoke(*args)
    assert second.returncode == 0, second.stderr
    assert len(trace.read_text(encoding="utf-8").splitlines()) == 2


def test_per_request_bypass_does_not_reconfigure_other_callers(
    resource_cli: ResourceCli,
) -> None:
    invoke, trace = resource_cli
    args = ("gh", "issue", "view", "42", "-R", "o/r", "--json", "title")
    for prefix in [(), ("--no-cache",), (), ("--ttl", "0"), ()]:
        reply = invoke(*prefix, *args, native=True)
        assert reply.returncode == 0, reply.stderr
    assert len(trace.read_text(encoding="utf-8").splitlines()) == 3


def test_lifecycle_serializes_restart_and_never_uses_pid_signals(
    resource_cli: ResourceCli,
) -> None:
    invoke, _ = resource_cli
    healthy = invoke("daemon", "status", native=True)
    assert healthy.returncode == 0 and json.loads(healthy.stdout)["status"] == "healthy"
    stopped = invoke("daemon", "stop", native=True)
    assert stopped.returncode == 0, stopped.stderr
    missing = invoke("daemon", "status", native=True)
    assert missing.returncode == 3 and json.loads(missing.stdout)["status"] == "missing"
    try:
        with ThreadPoolExecutor(max_workers=4) as pool:
            results = list(
                pool.map(lambda _: invoke("daemon", "start", native=True), range(4))
            )
        assert all(result.returncode == 0 for result in results), [
            r.stderr for r in results
        ]
        restarted = invoke("daemon", "restart", native=True)
        assert restarted.returncode == 0, restarted.stderr
        assert invoke("daemon", "status", native=True).returncode == 0
    finally:
        final = invoke("daemon", "stop", native=True)
        assert final.returncode == 0, final.stderr


def test_binding_cache_controls_share_the_cli_cache(resource_cli: ResourceCli) -> None:
    invoke, trace = resource_cli
    code = (
        "from ghd.bindings import gh_read; "
        "args=['issue','view','42','-R','o/r','--json','title']; "
        "assert gh_read(args).exit_code == 0; "
        "assert gh_read(args,no_cache=True).exit_code == 0; "
        "assert gh_read(args).source == 'fresh'; "
        "assert gh_read(args,ttl_ms=0).exit_code == 0"
    )
    response = invoke(python_code=code)
    assert response.returncode == 0, response.stderr
    assert len(trace.read_text(encoding="utf-8").splitlines()) == 3


def test_configuration_precedence_and_invalid_restart_preserve_custody(
    resource_cli: ResourceCli,
) -> None:
    invoke, trace = resource_cli
    config = next((trace.parent / "state").glob("identities-v1/*")) / "ghd.json"
    config.write_text('{"GHD_FRESH_MS":0}', encoding="utf-8")
    config.chmod(0o600)
    args = ("issue", "view", "42", "-R", "o/r", "--json", "title")
    try:
        started = invoke(
            "daemon",
            "restart",
            native=True,
            context={"GHD_CONFIG": str(config), "GHD_FRESH_MS": None},
        )
        assert started.returncode == 0, started.stderr
        for _ in range(2):
            response = invoke(*args)
            assert response.returncode == 0, response.stderr
        assert len(trace.read_text(encoding="utf-8").splitlines()) == 2
        overridden = invoke(
            "daemon", "restart", native=True, context={"GHD_CONFIG": str(config)}
        )
        assert overridden.returncode == 0, overridden.stderr
        for _ in range(2):
            response = invoke(*args)
            assert response.returncode == 0, response.stderr
        assert len(trace.read_text(encoding="utf-8").splitlines()) == 3
        config.write_text('{"unknown":0}', encoding="utf-8")
        rejected = invoke(
            "daemon", "restart", native=True, context={"GHD_CONFIG": str(config)}
        )
        assert rejected.returncode != 0 and "invalid GHD_CONFIG" in rejected.stderr
        assert invoke("daemon", "status", native=True).returncode == 0
    finally:
        assert invoke("daemon", "stop", native=True).returncode == 0


def test_stop_refuses_active_work_and_flush_keeps_overtaken_reads_out(
    resource_cli: ResourceCli,
) -> None:
    invoke, trace = resource_cli
    hold = trace.with_name("operation-hold")
    hold.write_text("held", encoding="utf-8")
    args = ("issue", "view", "42", "-R", "o/r", "--json", "title")
    with ThreadPoolExecutor(max_workers=1) as pool:
        pending = pool.submit(invoke, *args)
        try:
            deadline = time.monotonic() + 5
            while not trace.with_name("operation-started").exists():
                assert time.monotonic() < deadline, "upstream did not start"
                time.sleep(0.01)
            stopped = invoke("daemon", "stop", native=True)
            assert stopped.returncode != 0 and "active" in stopped.stderr
            flushed = invoke("cache", "flush", native=True)
            assert flushed.returncode == 0, flushed.stderr
        finally:
            hold.write_text("released", encoding="utf-8")
        result = pending.result()
    assert result.returncode == 0, result.stderr
    retry = invoke(*args)
    assert retry.returncode == 0, retry.stderr
    assert len(trace.read_text(encoding="utf-8").splitlines()) == 2, (
        "the overtaken read was returned but must not be cached"
    )


def test_controlled_snapshot_refuses_an_old_daemon_that_ignores_policy(
    resource_cli: ResourceCli,
) -> None:
    invoke, trace = resource_cli
    endpoint = next((trace.parent / "state").glob("identities-v1/*/endpoint-p*"))
    original = endpoint.read_bytes()
    paths: list[str] = []

    class OldSnapshotDaemon(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_args: object, **_kwargs: object) -> None:
            pass

        def do_POST(self) -> None:  # pylint: disable=invalid-name
            paths.append(self.path)
            self.rfile.read(int(self.headers.get("Content-Length", "0")))
            # The #13 route knows no request-policy header and returns cached JSON.
            body = b'\x0a\x0f{"cached":true}\x12\x05fresh'
            self.send_response(200 if self.path == "/v2/snapshot" else 404)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    with http.server.HTTPServer(("127.0.0.1", 0), OldSnapshotDaemon) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            token = original.decode().split()[1]
            endpoint.write_text(f"{server.server_port} {token}\n", encoding="utf-8")
            ordinary = invoke("snapshot", "-R", "o/r", native=True)
            assert ordinary.returncode == 0, ordinary.stderr
            for prefix in [("--no-cache",), ("--ttl", "0")]:
                refused = invoke(*prefix, "snapshot", "-R", "o/r", native=True)
                assert refused.returncode != 0 and not refused.stdout
                assert "unsupported" in refused.stderr
            assert paths == ["/v2/snapshot", "/v3/snapshot", "/v3/snapshot"]
        finally:
            endpoint.write_bytes(original)
            server.shutdown()
            thread.join(timeout=5)


def test_writers_lists_a_live_write_and_never_clears_it(
    resource_cli: ResourceCli,
) -> None:
    invoke, trace = resource_cli
    assert json.loads(invoke("writers", native=True).stdout) == {"writers": []}
    hold = trace.with_name("operation-hold")
    hold.write_text("held", encoding="utf-8")
    with ThreadPoolExecutor(max_workers=1) as pool:
        write = pool.submit(
            invoke, "issue", "edit", "42", "-R", "o/r", "--title", "changed"
        )
        try:
            deadline = time.monotonic() + 5
            while not trace.with_name("operation-started").exists():
                assert time.monotonic() < deadline, "the write did not start"
                time.sleep(0.01)
            cleared = json.loads(invoke("writers", "clear", native=True).stdout)
            status = json.loads(invoke("daemon", "status", native=True).stdout)
        finally:
            hold.write_text("released", encoding="utf-8")
        assert write.result().returncode == 0
    assert cleared["cleared"] == 0 and cleared["repaired"] is False
    assert [writer["state"] for writer in cleared["writers"]] == ["running"]
    assert cleared["writers"][0]["pids"]
    assert [writer["state"] for writer in status["writers"]] == ["running"]
    assert status["status"] == "healthy" and status["other_daemons"] == []
    assert json.loads(invoke("writers", native=True).stdout) == {"writers": []}


def test_writers_clear_repairs_a_partly_deleted_journal(
    resource_cli: ResourceCli,
) -> None:
    invoke, trace = resource_cli
    write = ("issue", "edit", "42", "-R", "o/r", "--title", "changed")
    assert invoke(*write).returncode == 0
    (trace.parent / "state" / "coherence-v1" / "journal").unlink()
    broken = invoke(*write)
    assert broken.returncode != 0 and "ghd writers clear" in broken.stderr
    repaired = invoke("writers", "clear", native=True)
    assert repaired.returncode == 0, repaired.stderr
    assert json.loads(repaired.stdout)["repaired"] is True
    assert invoke(*write).returncode == 0


def daemon_status(invoke: Callable[..., subprocess.CompletedProcess[str]]) -> str:
    return str(json.loads(invoke("daemon", "status", native=True).stdout)["status"])


@pytest.mark.parametrize("resource_cli", [{"GHD_IDLE_EXIT_MS": "1500"}], indirect=True)
def test_an_idle_daemon_exits_but_not_while_it_serves(
    resource_cli: ResourceCli,
) -> None:
    invoke, trace = resource_cli
    args = ("issue", "view", "42", "-R", "o/r", "--json", "title")
    hold = trace.with_name("operation-hold")
    hold.write_text("held", encoding="utf-8")
    with ThreadPoolExecutor(max_workers=1) as pool:
        pending = pool.submit(invoke, *args)
        try:
            deadline = time.monotonic() + 5
            while not trace.with_name("operation-started").exists():
                assert time.monotonic() < deadline, "upstream did not start"
                time.sleep(0.01)
            time.sleep(3.2)
        finally:
            hold.write_text("released", encoding="utf-8")
        served = pending.result()
    assert served.returncode == 0, "two idle periods passed while it was serving"
    # Status itself is a request, so leave the daemon alone before asking.
    time.sleep(5)
    assert daemon_status(invoke) == "missing"


@pytest.mark.parametrize("resource_cli", [{"GHD_IDLE_EXIT_MS": "0"}], indirect=True)
def test_idle_exit_can_be_turned_off(resource_cli: ResourceCli) -> None:
    invoke, _ = resource_cli
    time.sleep(2)
    assert daemon_status(invoke) == "healthy"


def test_a_new_daemon_retires_an_older_protocol(resource_cli: ResourceCli) -> None:
    invoke, trace = resource_cli
    own = next((trace.parent / "state").glob("identities-v1/*/endpoint-p*"))
    asked: list[str] = []
    done = threading.Event()

    class OlderDaemon(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_args: object, **_kwargs: object) -> None:
            pass

        def do_POST(self) -> None:  # pylint: disable=invalid-name
            asked.append(self.path)
            self.send_response(200)
            self.send_header("Content-Length", "0")
            self.end_headers()
            done.set()

    with http.server.HTTPServer(("127.0.0.1", 0), OlderDaemon) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        older = own.with_name("endpoint-p6")
        older.write_text(f"{server.server_port} old-token\n", encoding="utf-8")
        older.chmod(0o600)
        try:
            restarted = invoke("daemon", "restart", native=True)
            assert restarted.returncode == 0, restarted.stderr
            assert done.wait(10), "the older daemon was never asked to stop"
            assert set(asked) == {"/v1/admin/stop"}
        finally:
            older.unlink(missing_ok=True)
            assert invoke("daemon", "stop", native=True).returncode == 0
            server.shutdown()
            thread.join(timeout=5)


@pytest.mark.skipif(is_windows(), reason="a running program cannot be replaced")
def test_a_replaced_program_still_serves_and_restart_keeps_running_reads(
    resource_cli: ResourceCli, tmp_path: Path
) -> None:
    invoke, trace = resource_cli
    installed = Path(sys.executable).parent / cli_binary_name()
    program = tmp_path / ("upgraded-" + cli_binary_name())
    shutil.copy2(installed, program)
    context: dict[str, str | None] = {"GHD_EXE": str(program)}
    args = ("issue", "view", "42", "-R", "o/r", "--json", "title")
    hold = trace.with_name("operation-hold")
    try:
        assert invoke("daemon", "stop", native=True).returncode == 0
        started = invoke("daemon", "start", native=True, context=context)
        assert started.returncode == 0, started.stderr
        program.unlink()
        shutil.copy2(installed, program)
        upgraded = invoke(*args)
        assert upgraded.returncode == 0, upgraded.stderr
        hold.write_text("held", encoding="utf-8")
        with ThreadPoolExecutor(max_workers=1) as pool:
            pending = pool.submit(invoke, "issue", "view", "43", *args[3:])
            try:
                deadline = time.monotonic() + 5
                while not trace.with_name("operation-started").exists():
                    assert time.monotonic() < deadline, "upstream did not start"
                    time.sleep(0.01)
                restarted = invoke("daemon", "restart", native=True, context=context)
            finally:
                hold.write_text("released", encoding="utf-8")
            result = pending.result()
        assert restarted.returncode == 0, restarted.stderr
        assert result.returncode == 0, "the restart cut off a running read"
        assert daemon_status(invoke) == "healthy"
    finally:
        assert invoke("daemon", "stop", native=True).returncode == 0
