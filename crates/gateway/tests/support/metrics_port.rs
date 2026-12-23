//! The authenticated Gateway process suites share a single host network.
use hiroute_diagnostics::files::{FileSafetyError, PrivateDir, VerifiedFile, WRITER_LOCK_FILE};
use std::path::Path;
use std::time::{Duration, Instant};

pub fn reserve() -> VerifiedFile {
    let root = Path::new(env!("CARGO_BIN_EXE_hirouted")).with_file_name("gateway-test-9317");
    let dir = PrivateDir::open_or_create(&root).unwrap();
    let lock = dir.open_lock(WRITER_LOCK_FILE).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match lock.try_lock_exclusive() {
            Ok(()) => return lock,
            Err(FileSafetyError::Locked) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(error) => panic!("cannot reserve metrics port for process test: {error:?}"),
        }
    }
}
