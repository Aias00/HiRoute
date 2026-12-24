use crate::{PgConfig, PgError};
use deadpool_postgres::{
    Hook, HookError, Manager, ManagerConfig, Pool, PoolError, RecyclingMethod, Runtime,
};
use std::{
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio_postgres_rustls::MakeRustlsConnect;

pub type PgSession = deadpool_postgres::Client;

#[derive(Clone)]
pub struct PgPool {
    pub(crate) pool: Pool,
    pub(crate) config: Arc<PgConfig>,
    pub(crate) backup_admission: Arc<AtomicBool>,
    pub(crate) backup_frozen: Arc<AtomicBool>,
    pub(crate) observation_query_enabled: Arc<AtomicBool>,
    pub(crate) compensation_installed: Arc<AtomicBool>,
    backup_lock_since: Arc<OnceLock<Instant>>,
}

#[derive(Debug, serde::Serialize)]
pub struct ServerIdentity {
    pub username: String,
    pub database: String,
    pub schema: String,
    pub server_version_num: i32,
    pub tls_version: String,
    pub backend_pid: i32,
}

impl PgPool {
    pub async fn open(config: PgConfig) -> Result<Self, PgError> {
        config.validate()?;
        let (password, ca) = config.material().await?;
        let certificates = rustls_pemfile::certs(&mut ca.as_slice())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| PgError::Tls)?;
        if certificates.is_empty() {
            return Err(PgError::Tls);
        }
        let mut roots = rustls::RootCertStore::empty();
        for certificate in certificates {
            roots.add(certificate).map_err(|_| PgError::Tls)?;
        }
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|_| PgError::Tls)?
        .with_root_certificates(roots)
        .with_no_client_auth();
        let mut connection = tokio_postgres::Config::new();
        connection.host(&config.host).port(config.port).dbname(&config.database)
            .user(&config.username).password(password.as_slice())
            .ssl_mode(tokio_postgres::config::SslMode::Require)
            .connect_timeout(Duration::from_millis(config.connect_timeout_ms))
            .application_name("hiroute-management")
            .options(format!("-c search_path=pg_catalog,{} -c statement_timeout={} -c idle_in_transaction_session_timeout={}",
                config.schema, config.statement_timeout_ms, config.statement_timeout_ms));
        let manager = Manager::from_config(
            connection,
            MakeRustlsConnect::new(tls),
            ManagerConfig {
                recycling_method: RecyclingMethod::Fast,
            },
        );
        let result = Self::build(config, manager)?;
        result.identity().await?;
        Ok(result)
    }

    fn build(config: PgConfig, manager: Manager) -> Result<Self, PgError> {
        let backup_admission = Arc::new(AtomicBool::new(false));
        let backup_lock_since = Arc::new(OnceLock::<Instant>::new());
        let create_admission = backup_admission.clone();
        let recycle_since = backup_lock_since.clone();
        let pool = Pool::builder(manager)
            .max_size(config.pool_max_size)
            .wait_timeout(Some(Duration::from_millis(config.acquire_timeout_ms)))
            .create_timeout(Some(Duration::from_millis(config.connect_timeout_ms)))
            .recycle_timeout(Some(Duration::from_millis(config.connect_timeout_ms)))
            .runtime(Runtime::Tokio1)
            .post_create(Hook::async_fn(move |session, _| {
                let participating = create_admission.load(Ordering::Acquire);
                Box::pin(async move {
                    if participating {
                        crate::backup_gate::hold_runtime_lock(session)
                            .await
                            .map_err(HookError::Backend)?;
                    }
                    Ok(())
                })
            }))
            .pre_recycle(Hook::sync_fn(move |_, metrics| {
                // Discard startup backends that may predate the T16 lock hook.
                if recycle_since
                    .get()
                    .is_some_and(|since| metrics.created <= *since)
                {
                    return Err(HookError::message(
                        "connection predates backup participation",
                    ));
                }
                Ok(())
            }))
            .build()
            .map_err(|_| PgError::Configuration)?;
        Ok(Self {
            pool,
            config: Arc::new(config),
            backup_admission,
            backup_frozen: Arc::new(AtomicBool::new(false)),
            observation_query_enabled: Arc::new(AtomicBool::new(false)),
            compensation_installed: Arc::new(AtomicBool::new(false)),
            backup_lock_since,
        })
    }

    pub(crate) fn enable_backup_admission(&self) {
        // Turn on the creation hook before recording which backends predate it.
        self.backup_admission.store(true, Ordering::Release);
        self.backup_lock_since.get_or_init(Instant::now);
    }

    pub async fn get(&self) -> Result<PgSession, PgError> {
        let session = self.raw_get().await?;
        if self.backup_admission.load(Ordering::Acquire) {
            crate::backup_gate::require_open(&session, &self.config.schema).await?;
        }
        Ok(session)
    }

    /// Check out a runtime session using the backup participant's shared freeze
    /// flag. The participant and runtime locks fence backup cuts while avoiding
    /// a backup-gate query on every telemetry, read or sync operation.
    pub async fn get_fast(&self) -> Result<PgSession, PgError> {
        if self.backup_frozen.load(Ordering::Acquire) {
            return Err(PgError::Permission);
        }
        let session = self.raw_get().await;
        if self.backup_frozen.load(Ordering::Acquire) {
            return Err(PgError::Permission);
        }
        let session = session?;
        if self.backup_admission.load(Ordering::Acquire)
            && self
                .backup_lock_since
                .get()
                .is_none_or(|since| PgSession::metrics(&session).created <= *since)
        {
            // Admission can switch on while a checkout is already in progress.
            crate::backup_gate::hold_runtime_lock(&session)
                .await
                .map_err(PgError::database)?;
            if self.backup_frozen.load(Ordering::Acquire) {
                return Err(PgError::Permission);
            }
        }
        Ok(session)
    }

    pub(crate) async fn get_for_direct_usage(&self) -> Result<PgSession, PgError> {
        self.get_fast().await
    }

    pub(crate) async fn raw_get(&self) -> Result<PgSession, PgError> {
        // One deadline covers waiting, recycling and connection establishment,
        // rather than allowing each pool phase to consume the full wait budget.
        tokio::time::timeout(
            Duration::from_millis(self.config.acquire_timeout_ms),
            self.pool.get(),
        )
        .await
        .map_err(|_| PgError::AcquireTimeout)?
        .map_err(|error| match error {
            PoolError::Timeout(_) => PgError::AcquireTimeout,
            PoolError::Backend(error) if error.code().is_none() => PgError::Connection,
            PoolError::Backend(error) | PoolError::PostCreateHook(HookError::Backend(error)) => {
                PgError::database(error)
            }
            _ => PgError::Connection,
        })
    }

    pub fn status(&self) -> deadpool_postgres::Status {
        self.pool.status()
    }
    pub fn close(&self) {
        self.pool.close();
    }

    pub(crate) async fn identity(&self) -> Result<ServerIdentity, PgError> {
        let connection = self.get().await?;
        let row = connection.query_one("SELECT current_user::text,current_database()::text,current_setting('server_version_num')::int,pg_backend_pid(),ssl,version FROM pg_stat_ssl WHERE pid=pg_backend_pid()", &[])
            .await.map_err(PgError::database)?;
        let version: i32 = row.get(2);
        // T91 qualifies PostgreSQL 16 with the current 16.16 patch minimum.
        if !(160016..170000).contains(&version) {
            return Err(PgError::UnsupportedServer);
        }
        if !row.get::<_, bool>(4) {
            return Err(PgError::Tls);
        }
        Ok(ServerIdentity {
            username: row.get(0),
            database: row.get(1),
            schema: self.config.schema.clone(),
            server_version_num: version,
            tls_version: row.get(5),
            backend_pid: row.get(3),
        })
    }

    /// Runtime readiness rejects owner/admin roles and schema creation rights.
    pub async fn probe(&self) -> Result<ServerIdentity, PgError> {
        let identity = self.identity().await?;
        self.runtime_schema().await?;
        Ok(identity)
    }

    pub(crate) async fn check_runtime_role(
        &self,
        connection: &deadpool_postgres::Transaction<'_>,
    ) -> Result<(), PgError> {
        let row = connection.query_one("SELECT rolsuper OR rolcreatedb OR rolcreaterole OR rolreplication OR rolbypassrls,has_database_privilege(current_database(),'CREATE'),has_database_privilege(current_database(),'TEMP'),has_schema_privilege($1,'CREATE'),has_schema_privilege($1,'USAGE'),has_schema_privilege('public','CREATE'),EXISTS(SELECT 1 FROM pg_auth_members WHERE member=(SELECT oid FROM pg_roles WHERE rolname=current_user)) FROM pg_roles WHERE rolname=current_user", &[&self.config.schema])
            .await.map_err(PgError::database)?;
        if row.get::<_, bool>(0)
            || row.get::<_, bool>(1)
            || row.get::<_, bool>(2)
            || row.get::<_, bool>(3)
            || !row.get::<_, bool>(4)
            || row.get::<_, bool>(5)
            || row.get::<_, bool>(6)
        {
            return Err(PgError::Permission);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn clones_share_fast_freeze_and_capability_flags() {
        let config = serde_json::from_value(serde_json::json!({
            "host": "localhost", "port": 5432, "database": "test", "username": "test",
            "schema": "test", "password_file": "password", "ca_file": "ca.pem"
        }))
        .unwrap();
        let pool = PgPool::build(
            config,
            Manager::new(tokio_postgres::Config::new(), tokio_postgres::NoTls),
        )
        .unwrap();
        let clone = pool.clone();

        pool.close();
        assert!(matches!(
            clone.get_for_direct_usage().await,
            Err(PgError::Connection)
        ));
        assert!(matches!(clone.get_fast().await, Err(PgError::Connection)));
        assert!(!clone.observation_query_enabled.load(Ordering::Relaxed));
        assert!(!clone.compensation_installed.load(Ordering::Acquire));

        pool.backup_frozen.store(true, Ordering::Release);
        pool.observation_query_enabled
            .store(true, Ordering::Relaxed);
        pool.compensation_installed.store(true, Ordering::Release);
        assert!(matches!(
            clone.get_for_direct_usage().await,
            Err(PgError::Permission)
        ));
        assert!(matches!(clone.get_fast().await, Err(PgError::Permission)));
        assert!(clone.observation_query_enabled.load(Ordering::Relaxed));
        assert!(clone.compensation_installed.load(Ordering::Acquire));
    }
}
