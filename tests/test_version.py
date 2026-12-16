from ghd import __version__


def test_version_is_set() -> None:
    assert __version__ == "0.3.0"
