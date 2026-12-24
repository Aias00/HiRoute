//! Observe only successful plaintext writes after TLS; never inspect payloads.
use super::completion_witness::WriteWitness;
use super::*;

pub(super) struct WitnessIo {
    inner: Stream,
    witness: Arc<WriteWitness>,
}
impl WitnessIo {
    pub(super) fn new(inner: Stream, witness: Arc<WriteWitness>) -> Self {
        Self { inner, witness }
    }
}
impl std::fmt::Debug for WitnessIo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WitnessIo")
            .field("id", &self.inner.id())
            .finish_non_exhaustive()
    }
}
impl Drop for WitnessIo {
    fn drop(&mut self) {
        self.witness.failed();
    }
}
impl AsyncRead for WitnessIo {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(self.get_mut().inner.as_mut()).poll_read(cx, buf)
    }
}
impl AsyncWrite for WitnessIo {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        match Pin::new(this.inner.as_mut()).poll_write(cx, bytes) {
            Poll::Ready(Ok(n)) => {
                this.witness.observe_written(&bytes[..n]);
                Poll::Ready(Ok(n))
            }
            Poll::Ready(Err(error)) => {
                this.witness.io_failed();
                Poll::Ready(Err(error))
            }
            Poll::Pending => Poll::Pending,
        }
    }
    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        match Pin::new(this.inner.as_mut()).poll_write_vectored(cx, bytes) {
            Poll::Ready(Ok(n)) => {
                this.witness.observe_written_vectored(bytes, n);
                Poll::Ready(Ok(n))
            }
            Poll::Ready(Err(error)) => {
                this.witness.io_failed();
                Poll::Ready(Err(error))
            }
            Poll::Pending => Poll::Pending,
        }
    }
    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match Pin::new(this.inner.as_mut()).poll_flush(cx) {
            Poll::Ready(Ok(())) => {
                this.witness.flushed();
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(error)) => {
                this.witness.io_failed();
                Poll::Ready(Err(error))
            }
            Poll::Pending => Poll::Pending,
        }
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let result = Pin::new(this.inner.as_mut()).poll_shutdown(cx);
        if result.is_ready() {
            this.witness.failed();
        }
        result
    }
}
#[async_trait]
impl Shutdown for WitnessIo {
    async fn shutdown(&mut self) {
        self.witness.failed();
        self.inner.shutdown().await;
    }
}
impl UniqueID for WitnessIo {
    fn id(&self) -> UniqueIDType {
        self.inner.id()
    }
}
impl Ssl for WitnessIo {
    fn get_ssl(&self) -> Option<&pingora_core::protocols::tls::TlsRef> {
        self.inner.get_ssl()
    }
    fn get_ssl_digest(&self) -> Option<Arc<pingora_core::protocols::tls::SslDigest>> {
        self.inner.get_ssl_digest()
    }
    fn selected_alpn_proto(&self) -> Option<ALPN> {
        self.inner.selected_alpn_proto()
    }
}
impl GetTimingDigest for WitnessIo {
    fn get_timing_digest(&self) -> Vec<Option<pingora_core::protocols::TimingDigest>> {
        self.inner.get_timing_digest()
    }
}
impl GetProxyDigest for WitnessIo {
    fn get_proxy_digest(&self) -> Option<Arc<pingora_core::protocols::raw_connect::ProxyDigest>> {
        self.inner.get_proxy_digest()
    }
}
impl GetSocketDigest for WitnessIo {
    fn get_socket_digest(&self) -> Option<Arc<pingora_core::protocols::SocketDigest>> {
        self.inner.get_socket_digest()
    }
}
#[async_trait]
impl Peek for WitnessIo {
    async fn try_peek(&mut self, buf: &mut [u8]) -> io::Result<bool> {
        self.inner.try_peek(buf).await
    }
}
