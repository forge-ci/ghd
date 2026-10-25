// Native platform paths are denied in every ghd source (kernal-api owns
// them), even when nothing else in the file selects a host with
// cfg.
fn touches_native_path() {
    let windows_sys = ();
}

fn main() {}
