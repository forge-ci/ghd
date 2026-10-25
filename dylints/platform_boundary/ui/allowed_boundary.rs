// The control fixture: excluded from the lint's scope by filename, it
// stands in for code outside this workspace (kernal-api's own selector
// root, which ghd depends on instead of carrying platform bindings). No
// workspace path is exempt any more (`[allow] platform-selector = ""`);
// this file only proves the scope filter itself works. Feature/test cfg
// without a host selector is allowed everywhere in the workspace, as the
// non-host items below show.

#[cfg(target_os = "linux")]
mod selected {
    pub fn f() -> u8 {
        1
    }
}

#[cfg(feature = "tokio-console")]
fn feature_gated() {}

#[cfg(test)]
mod tests {
    #[test]
    fn neutral() {
        assert_eq!(super::selected::f(), 1);
    }
}

fn main() {}
