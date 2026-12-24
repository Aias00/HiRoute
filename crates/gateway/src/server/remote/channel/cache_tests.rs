use super::*;

use std::sync::atomic::{AtomicU64, Ordering};

struct Credentials(PathBuf);

impl Credentials {
    async fn new() -> (Self, ManagementChannel) {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let directory = Self(std::env::temp_dir().join(format!(
            "hiroute-channel-cache-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        )));
        std::fs::create_dir_all(&directory.0).unwrap();
        let ca = include_bytes!("fixtures/root.pem");
        std::fs::write(directory.0.join("ca.pem"), ca).unwrap();
        std::fs::write(directory.0.join("token"), "projected-v1\n").unwrap();
        let management = ManagementChannel::new(
            "https://management.ns.svc".parse().unwrap(),
            directory.0.join("ca.pem"),
            directory.0.join("token"),
            Duration::from_secs(2),
        )
        .unwrap();
        // A lazy channel exercises credential preparation without opening sockets.
        *management.inner.connection.write().await = Some(TrustedConnection {
            ca_bundle: ca.to_vec(),
            channel: Endpoint::from_static("http://management.test").connect_lazy(),
            ca_stamp: None,
            token: None,
        });
        (directory, management)
    }

    fn replace(&self, name: &str, contents: &[u8]) {
        let replacement = self.0.join("replacement");
        std::fs::write(&replacement, contents).unwrap();
        std::fs::rename(replacement, self.0.join(name)).unwrap();
    }
}

impl Drop for Credentials {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn authorization(management: &ManagementChannel) -> String {
    let (_, request) = management.prepare_rpc(()).await.unwrap();
    request
        .metadata()
        .get("authorization")
        .unwrap()
        .to_str()
        .unwrap()
        .into()
}

#[tokio::test]
async fn unchanged_credentials_reuse_bytes_and_allow_concurrent_readers() {
    let (_directory, management) = Credentials::new().await;
    assert_eq!(authorization(&management).await, "Bearer projected-v1");
    let connection = management.inner.connection.read().await;
    let bytes = connection
        .as_ref()
        .unwrap()
        .token
        .as_ref()
        .unwrap()
        .bytes
        .clone();
    // Holding another reader must not prevent a cache hit from completing.
    assert_eq!(authorization(&management).await, "Bearer projected-v1");
    drop(connection);
    let connection = management.inner.connection.read().await;
    assert!(Arc::ptr_eq(
        &bytes,
        &connection.as_ref().unwrap().token.as_ref().unwrap().bytes,
    ));
}

#[tokio::test]
async fn detects_same_size_overwrites_atomic_replacements_and_invalid_credentials() {
    let (directory, management) = Credentials::new().await;
    assert_eq!(authorization(&management).await, "Bearer projected-v1");
    std::fs::write(directory.0.join("token"), "projected-v2\n").unwrap();
    assert_eq!(authorization(&management).await, "Bearer projected-v2");
    directory.replace("token", b"projected-v3\n");
    assert_eq!(authorization(&management).await, "Bearer projected-v3");

    // Identical roots at a new inode preserve the already established channel.
    directory.replace("ca.pem", include_bytes!("fixtures/root.pem"));
    assert_eq!(authorization(&management).await, "Bearer projected-v3");
    directory.replace("token", b"invalid token");
    assert!(matches!(
        management.prepare_rpc(()).await,
        Err(ManagementChannelError::TokenInvalid),
    ));
    directory.replace("token", b"projected-v4\n");
    assert_eq!(authorization(&management).await, "Bearer projected-v4");
    directory.replace("ca.pem", b"damaged roots");
    assert!(matches!(
        management.prepare_rpc(()).await,
        Err(ManagementChannelError::TrustBundleInvalid),
    ));
    assert!(management.inner.connection.read().await.is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn projected_symlink_rotation_is_visible_on_the_next_call() {
    use std::os::unix::fs::symlink;

    let (directory, management) = Credentials::new().await;
    std::fs::write(directory.0.join("token-v1"), "projected-v1\n").unwrap();
    std::fs::write(directory.0.join("token-v2"), "projected-v2\n").unwrap();
    std::fs::remove_file(directory.0.join("token")).unwrap();
    symlink("token-v1", directory.0.join("token")).unwrap();
    assert_eq!(authorization(&management).await, "Bearer projected-v1");
    symlink("token-v2", directory.0.join("next-token")).unwrap();
    std::fs::rename(directory.0.join("next-token"), directory.0.join("token")).unwrap();
    assert_eq!(authorization(&management).await, "Bearer projected-v2");
    std::fs::remove_file(directory.0.join("ca.pem")).unwrap();
    assert!(matches!(
        management.prepare_rpc(()).await,
        Err(ManagementChannelError::TrustBundleRead),
    ));
    assert!(management.inner.connection.read().await.is_none());
}
