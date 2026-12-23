//! Real authenticated Gateway processes share the host network in these suites.
use std::fs::{File, OpenOptions};
use std::path::Path;

pub fn reserve() -> File {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(Path::new(env!("CARGO_BIN_EXE_hirouted")).with_file_name("gateway-test-9317.lock"))
        .unwrap();
    file.lock().unwrap();
    file
}
