pub mod account;
pub mod model;
mod network;
pub mod oauth;
pub mod platform;
pub mod protocol;
pub mod quota;
pub mod service;
pub mod store;
pub mod switcher;
pub mod tui;
pub mod update;
pub mod weekly;

#[cfg(test)]
pub mod test_support {
    pub fn temp_dir() -> tempfile::TempDir {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("temp/tests");
        std::fs::create_dir_all(&root).unwrap();
        tempfile::tempdir_in(root).unwrap()
    }
}
