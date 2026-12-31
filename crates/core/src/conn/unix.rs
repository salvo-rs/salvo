//! UnixListener module
#[cfg(unix)]
use std::fmt::{self, Debug, Formatter};
use std::fs::{Permissions, set_permissions};
use std::io::Result as IoResult;
use std::path::Path;
use std::sync::Arc;

use http::uri::Scheme;
use nix::unistd::{Gid, Uid, chown};
use tokio::net::{UnixListener as TokioUnixListener, UnixStream};

use super::admission::PendingAdmission;
use super::{Accepted, Acceptor, Listener};
use crate::Error;
use crate::conn::tcp::{DynTcpAcceptor, TcpCoupler, ToDynTcpAcceptor};
use crate::conn::{Holding, StraightStream};
use crate::fuse::{ArcFusePolicy, FuseInfo, TransProto};
use crate::http::Version;

/// `UnixListener` is used to create a Unix domain socket connection listener.
///
/// # Access Boundary & Three-Stage Responsibility Contract
///
/// Unix domain socket access control is enforced by filesystem permissions on both the socket
/// inode and every directory along its path. Because `UnixListener` binds in a multithreaded async
/// server where process-global `umask(2)` cannot be mutated thread-safely, setup is divided into
/// three explicit stages:
///
/// 1. **Directory preparation (Caller / Service Manager)**:
///    Before binding, the caller or service manager (such as `systemd` `RuntimeDirectory=`) must
///    create and verify a dedicated controlled parent directory (for example `/run/my-service`
///    with mode `0o700` for same-UID clients, or `0o750` owned by `<service>:<gateway-group>` when
///    a reverse-proxy group needs access) beneath non-world-writable ancestors. Verify with
///    [`std::fs::symlink_metadata`] that the parent is a real directory (not a symbolic link)
///    owned by the service UID with restricted mode bits, and unlink any stale socket file inside
///    that controlled directory before calling `bind`. Never bind directly inside a shared
///    world-writable directory such as `/tmp` or `/var/tmp`.
/// 2. **Binding & post-bind configuration (`UnixListener::try_bind`)**:
///    [`tokio::net::UnixListener::bind`] executes `bind(2)` and `listen(2)` **before**
///    [`Self::permissions`] (`chmod`) and [`Self::owner`] (`chown`) are applied by path. During
///    this bind-to-`chmod`/`chown` window, the socket inode already accepts connections with
///    `umask`-derived permissions; the controlled parent directory's traversal (`+x`) bits are
///    what prevent unrelated local accounts from connecting before socket permissions take effect.
/// 3. **Configuration-failure cleanup (`UnixListener::try_bind` vs Caller)**:
///    A failing `bind` never unlinks an existing path. If `bind` succeeds and a post-bind step
///    (`set_permissions`, `chown`, or `backlog`) fails, `try_bind` unlinks `path` **only** when
///    `symlink_metadata(path)` still matches the exact socket `(dev, ino)` created by `bind`,
///    preserving any path that was already replaced. Removing the socket on normal shutdown and
///    managing the parent directory lifecycle belong to the caller or service manager.
///
/// # Controlled Parent Directory Deployment Example
///
/// ```no_run
/// use std::fs::{DirBuilder, Permissions};
/// use std::io::{Error, ErrorKind};
/// use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
/// use std::path::Path;
///
/// use nix::unistd::Uid;
/// use salvo_core::conn::{Listener, UnixListener};
///
/// fn prepare_controlled_socket_dir(run_dir: &Path, sock_path: &Path) -> std::io::Result<()> {
///     let mut builder = DirBuilder::new();
///     builder.mode(0o700);
///     if let Err(err) = builder.create(run_dir)
///         && err.kind() != ErrorKind::AlreadyExists
///     {
///         return Err(err);
///     }
///
///     let meta = std::fs::symlink_metadata(run_dir)?;
///     if meta.file_type().is_symlink() || !meta.is_dir() {
///         return Err(Error::new(
///             ErrorKind::InvalidInput,
///             "socket parent path must be a real directory, not a symlink",
///         ));
///     }
///     if meta.uid() != Uid::effective().as_raw() {
///         return Err(Error::new(
///             ErrorKind::PermissionDenied,
///             "socket parent directory is not owned by the service UID",
///         ));
///     }
///     if meta.mode() & 0o077 != 0 {
///         return Err(Error::new(
///             ErrorKind::PermissionDenied,
///             "socket parent directory must restrict group and other access (expected 0o700)",
///         ));
///     }
///
///     match std::fs::symlink_metadata(sock_path) {
///         Ok(existing) if existing.file_type().is_socket() => {
///             std::fs::remove_file(sock_path)?;
///         }
///         Ok(_) => {
///             return Err(Error::new(
///                 ErrorKind::AlreadyExists,
///                 "refusing to unlink non-socket entry at socket path",
///             ));
///         }
///         Err(err) if err.kind() == ErrorKind::NotFound => {}
///         Err(err) => return Err(err),
///     }
///     Ok(())
/// }
///
/// #[tokio::main]
/// async fn main() -> std::io::Result<()> {
///     let run_dir = Path::new("/run/my-service");
///     let sock_path = run_dir.join("app.sock");
///     prepare_controlled_socket_dir(run_dir, &sock_path)?;
///
///     let acceptor = UnixListener::new(sock_path.clone())
///         .permissions(Permissions::from_mode(0o600))
///         .bind()
///         .await;
///     // Pass `acceptor` to `Server::new(acceptor).serve(router).await`, then unlink `&sock_path` on shutdown.
///     drop(acceptor);
///     let _ = std::fs::remove_file(&sock_path);
///     Ok(())
/// }
/// ```
#[cfg(unix)]
pub struct UnixListener<T> {
    path: T,
    permissions: Option<Permissions>,
    owner: Option<(Option<Uid>, Option<Gid>)>,
    #[cfg(feature = "socket2")]
    backlog: Option<u32>,
}

#[cfg(unix)]
impl<T: Debug> Debug for UnixListener<T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("UnixListener")
            .field("path", &self.path)
            .field("permissions", &self.permissions)
            .field("owner", &self.owner)
            .finish()
    }
}

#[cfg(unix)]
impl<T> UnixListener<T> {
    /// Creates a new `UnixListener` bound to the specified path.
    ///
    /// The caller must prepare a controlled parent directory (such as `0o700`) and remove any
    /// stale socket file inside it before binding. A failing `bind` never unlinks an existing
    /// path; see [`UnixListener`] for the full directory preparation, binding, and cleanup
    /// contract.
    #[cfg(not(feature = "socket2"))]
    #[inline]
    pub fn new(path: T) -> Self {
        Self {
            path,
            permissions: None,
            owner: None,
        }
    }
    /// Creates a new `UnixListener` bound to the specified path.
    ///
    /// The caller must prepare a controlled parent directory (such as `0o700`) and remove any
    /// stale socket file inside it before binding. A failing `bind` never unlinks an existing
    /// path; see [`UnixListener`] for the full directory preparation, binding, and cleanup
    /// contract.
    #[cfg(feature = "socket2")]
    #[inline]
    pub fn new(path: T) -> Self {
        Self {
            path,
            permissions: None,
            owner: None,
            backlog: None,
        }
    }

    /// Provides filesystem permissions to be applied after `bind(2)` succeeds.
    ///
    /// Because permissions are set by path after the socket begins listening, bind inside a
    /// controlled parent directory whose traversal (`+x`) permissions block unrelated accounts
    /// during setup. If applying permissions fails, `try_bind` unlinks only the newly bound
    /// socket inode.
    #[inline]
    #[must_use]
    pub fn permissions(mut self, permissions: impl Into<Option<Permissions>>) -> Self {
        self.permissions = permissions.into();
        self
    }

    /// Provides socket ownership (`uid`, `gid`) to be applied via `chown` after `bind(2)`
    /// succeeds.
    ///
    /// Because ownership is updated by path after the socket begins listening, bind inside a
    /// controlled parent directory that restricts traversal during setup. If `chown` fails,
    /// `try_bind` unlinks only the newly bound socket inode.
    #[inline]
    #[must_use]
    pub fn owner(mut self, uid: Option<u32>, gid: Option<u32>) -> Self {
        self.owner = Some((uid.map(Uid::from_raw), gid.map(Gid::from_raw)));
        self
    }

    cfg_feature! {
        #![feature = "socket2"]
        /// Set backlog capacity.
        #[inline]
    #[must_use]
        pub fn backlog(mut self, backlog: u32) -> Self {
            self.backlog = Some(backlog);
            self
        }
    }
}

#[cfg(unix)]
impl<T> UnixListener<T>
where
    T: AsRef<Path> + Send + Clone + 'static,
{
    async fn try_bind_with_hook<F>(
        self,
        after_bind_before_configure: F,
    ) -> crate::Result<UnixAcceptor>
    where
        F: FnOnce(&Path),
    {
        let path = self.path.as_ref();
        let inner = TokioUnixListener::bind(path)?;
        after_bind_before_configure(path);
        let local_addr = configure_bound_socket(path, || {
            if let Some(permissions) = self.permissions {
                set_permissions(path, permissions)?;
            }
            if let Some((uid, gid)) = self.owner {
                chown(path.as_os_str(), uid, gid).map_err(Error::other)?;
            }
            #[cfg(feature = "socket2")]
            if let Some(backlog) = self.backlog {
                let socket = socket2::SockRef::from(&inner);
                socket.listen(backlog as _)?;
            }
            Ok(inner.local_addr()?)
        })?;

        let holdings = vec![Holding {
            local_addr: local_addr.into(),
            #[cfg(not(feature = "http2-cleartext"))]
            http_versions: vec![Version::HTTP_11],
            #[cfg(feature = "http2-cleartext")]
            http_versions: vec![Version::HTTP_11, Version::HTTP_2],
            http_scheme: Scheme::HTTP,
        }];
        Ok(UnixAcceptor {
            inner,
            holdings,
            pending: None,
        })
    }
}

#[cfg(unix)]
impl<T> Listener for UnixListener<T>
where
    T: AsRef<Path> + Send + Clone + 'static,
{
    type Acceptor = UnixAcceptor;

    async fn try_bind(self) -> crate::Result<Self::Acceptor> {
        self.try_bind_with_hook(|_| {}).await
    }
}

// Only undo a successful bind. Never unlink a path left by a failing bind
// or one that has already been replaced during configuration.
fn configure_bound_socket<T>(
    path: &Path,
    configure: impl FnOnce() -> crate::Result<T>,
) -> crate::Result<T> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let identity = || {
        let metadata = std::fs::symlink_metadata(path).ok()?;
        metadata
            .file_type()
            .is_socket()
            .then(|| (metadata.dev(), metadata.ino()))
    };
    let bound = identity();
    configure().inspect_err(|_| {
        if bound.is_some() && bound == identity() {
            let _ = std::fs::remove_file(path);
        }
    })
}

/// Used to accept a Unix socket connection.
#[derive(Debug)]
pub struct UnixAcceptor {
    inner: TokioUnixListener,
    holdings: Vec<Holding>,
    pending: Option<PendingAdmission<UnixStream>>,
}

impl UnixAcceptor {
    /// Convert the `UnixAcceptor` into a boxed `DynTcpAcceptor`.
    pub fn into_boxed(self) -> Box<dyn DynTcpAcceptor> {
        Box::new(ToDynTcpAcceptor(self))
    }
}

#[cfg(unix)]
impl Acceptor for UnixAcceptor {
    type Coupler = TcpCoupler<Self::Stream>;
    type Stream = StraightStream<UnixStream>;

    #[inline]
    fn holdings(&self) -> &[Holding] {
        &self.holdings
    }

    #[inline]
    async fn accept(
        &mut self,
        fuse_policy: Option<ArcFusePolicy>,
    ) -> IoResult<Accepted<TcpCoupler<Self::Stream>, Self::Stream>> {
        loop {
            if self.pending.is_none() {
                let (conn, remote_addr) = self.inner.accept().await?;
                self.pending = Some(PendingAdmission::new(
                    conn,
                    FuseInfo {
                        trans_proto: TransProto::Tcp,
                        remote_addr: Arc::new(remote_addr).into(),
                        local_addr: self.holdings[0].local_addr.clone(),
                    },
                    fuse_policy.clone(),
                ));
            }
            let decision = self
                .pending
                .as_mut()
                .expect("pending set above")
                .decide()
                .await;
            let pending = self.pending.take().expect("pending set above");
            let Some(admitted) = decision else { continue };
            let conn_ctrl = pending.conn_ctrl;
            let fuse_config = admitted.config;
            return Ok(Accepted {
                coupler: TcpCoupler::new(),
                stream: StraightStream::new(
                    pending.incoming,
                    fuse_config,
                    conn_ctrl.clone(),
                    admitted.observer,
                ),
                fuse_config,
                conn_ctrl,
                local_addr: pending.info.local_addr,
                remote_addr: pending.info.remote_addr,
                http_scheme: Scheme::HTTP,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs::DirBuilder;
    use std::io::{ErrorKind, Write};
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
    use std::os::unix::net::{
        UnixListener as StdUnixListener, UnixStream as StdUnixStream,
    };
    use std::os::unix::process::CommandExt;
    use std::path::PathBuf;
    use std::process::Command;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::conn::{Accepted, Acceptor, Listener};

    const UNPRIV_CONNECT_PROBE_PATH_ENV: &str = "SALVO_UNIX_CONNECT_PROBE_PATH";
    const UNPRIV_CONNECT_PROBE_DROP_UID_ENV: &str = "SALVO_UNIX_CONNECT_PROBE_DROP_UID";
    const UNPRIV_CONNECT_PROBE_DROP_GID_ENV: &str = "SALVO_UNIX_CONNECT_PROBE_DROP_GID";
    const UNPRIV_CONNECT_PROBE_ALLOW_UNMAPPED_ENV: &str =
        "SALVO_UNIX_CONNECT_PROBE_ALLOW_UNMAPPED";

    #[derive(Clone, Copy)]
    struct UnprivilegedTarget {
        uid: u32,
        gid: u32,
        explicit: bool,
    }

    struct RestoreDirMode {
        path: PathBuf,
        mode: u32,
    }

    impl Drop for RestoreDirMode {
        fn drop(&mut self) {
            let _ = set_permissions(&self.path, Permissions::from_mode(self.mode));
        }
    }

    fn posix_tempdir() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("salvo-unix-test-")
            .tempdir_in("/tmp")
            .or_else(|_| tempfile::tempdir())
            .unwrap()
    }

    #[test]
    fn unix_socket_unprivileged_connect_probe() {
        let Some(sock_path) = std::env::var_os(UNPRIV_CONNECT_PROBE_PATH_ENV) else {
            return;
        };
        let allow_unmapped =
            std::env::var_os(UNPRIV_CONNECT_PROBE_ALLOW_UNMAPPED_ENV).is_some_and(|v| v == "1");
        if let Some(raw_gid) = std::env::var_os(UNPRIV_CONNECT_PROBE_DROP_GID_ENV) {
            let gid: u32 = raw_gid.to_string_lossy().parse().unwrap();
            match nix::unistd::setgid(Gid::from_raw(gid)) {
                Ok(()) => {}
                Err(nix::errno::Errno::EINVAL) if allow_unmapped => {
                    println!("SALVO_UNIX_PROBE_UNMAPPED_SKIPPED");
                    return;
                }
                Err(err) => panic!("failed to drop GID to {gid}: {err}"),
            }
        }
        if let Some(raw_uid) = std::env::var_os(UNPRIV_CONNECT_PROBE_DROP_UID_ENV) {
            let uid: u32 = raw_uid.to_string_lossy().parse().unwrap();
            match nix::unistd::setuid(Uid::from_raw(uid)) {
                Ok(()) => {}
                Err(nix::errno::Errno::EINVAL) if allow_unmapped => {
                    println!("SALVO_UNIX_PROBE_UNMAPPED_SKIPPED");
                    return;
                }
                Err(err) => panic!("failed to drop UID to {uid}: {err}"),
            }
        }
        assert!(
            !Uid::effective().is_root(),
            "probe must execute as an unprivileged account"
        );

        let err = StdUnixStream::connect(&sock_path)
            .expect_err("unrelated ordinary account must not connect through 0o700 parent dir");
        assert_eq!(
            err.kind(),
            ErrorKind::PermissionDenied,
            "expected PermissionDenied (EACCES) for {sock_path:?}, got {err:?}"
        );
        println!("SALVO_UNIX_PROBE_PERMISSION_DENIED");
    }

    fn configured_unprivileged_ids() -> Option<UnprivilegedTarget> {
        let raw_uid_env = std::env::var("SALVO_TEST_UNPRIVILEGED_UID").ok();
        let env_uid = raw_uid_env
            .as_deref()
            .and_then(|val| val.parse::<u32>().ok())
            .filter(|&uid| uid != 0 && uid != Uid::effective().as_raw());
        let env_gid = std::env::var("SALVO_TEST_UNPRIVILEGED_GID")
            .ok()
            .and_then(|val| val.parse::<u32>().ok());

        if let Some(uid) = env_uid {
            Some(UnprivilegedTarget {
                uid,
                gid: env_gid.unwrap_or(uid),
                explicit: true,
            })
        } else if raw_uid_env.is_none() && Uid::effective().is_root() {
            Some(UnprivilegedTarget {
                uid: 65534,
                gid: env_gid.unwrap_or(65534),
                explicit: false,
            })
        } else {
            None
        }
    }

    fn assert_unrelated_account_connect_denied(sock_path: &Path, target: UnprivilegedTarget) {
        let exe = std::env::current_exe().unwrap();
        let direct = Command::new(&exe)
            .args([
                "--exact",
                "conn::unix::tests::unix_socket_unprivileged_connect_probe",
                "--nocapture",
            ])
            .env(UNPRIV_CONNECT_PROBE_PATH_ENV, sock_path)
            .uid(target.uid)
            .gid(target.gid)
            .output();

        let output = match direct {
            Ok(out) => out,
            // Single-UID rootless user namespaces (`unshare -Ur`, rootless containers without
            // subuid mappings) report `euid == 0` while leaving UID/GID 65534 unmapped (`EINVAL`).
            Err(err) if err.kind() == ErrorKind::InvalidInput && !target.explicit => return,
            Err(err) if err.kind() == ErrorKind::PermissionDenied && Uid::effective().is_root() => {
                // If the test binary resides under a mode-0o700 build directory (e.g. /root),
                // exec as root first and drop UID/GID inside the probe before connecting.
                let mut cmd = Command::new(&exe);
                cmd.args([
                    "--exact",
                    "conn::unix::tests::unix_socket_unprivileged_connect_probe",
                    "--nocapture",
                ])
                .env(UNPRIV_CONNECT_PROBE_PATH_ENV, sock_path)
                .env(UNPRIV_CONNECT_PROBE_DROP_UID_ENV, target.uid.to_string())
                .env(UNPRIV_CONNECT_PROBE_DROP_GID_ENV, target.gid.to_string());
                if !target.explicit {
                    cmd.env(UNPRIV_CONNECT_PROBE_ALLOW_UNMAPPED_ENV, "1");
                }
                cmd.output().unwrap()
            }
            Err(err) => panic!("failed to spawn unprivileged connect probe: {err:?}"),
        };

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let probe_ok = stdout.contains("SALVO_UNIX_PROBE_PERMISSION_DENIED")
            || (!target.explicit && stdout.contains("SALVO_UNIX_PROBE_UNMAPPED_SKIPPED"));
        assert!(
            output.status.success() && probe_ok,
            "unprivileged connect probe failed (status={:?}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status
        );
    }

    #[tokio::test]
    async fn test_unix_listener() {
        let dir = posix_tempdir();
        set_permissions(dir.path(), Permissions::from_mode(0o700)).unwrap();
        let sock_file = dir.path().join("test-salvo.sock");
        let mut acceptor = UnixListener::new(sock_file.clone())
            .permissions(Permissions::from_mode(0o600))
            .bind()
            .await;

        let connect_file = sock_file.clone();
        tokio::spawn(async move {
            let mut stream = tokio::net::UnixStream::connect(connect_file).await.unwrap();
            stream.write_i32(518).await.unwrap();
        });

        let Accepted { mut stream, .. } = acceptor.accept(None).await.unwrap();
        assert_eq!(stream.read_i32().await.unwrap(), 518);
        std::fs::remove_file(&sock_file).unwrap();
    }

    #[tokio::test]
    async fn controlled_parent_dir_blocks_unrelated_account_before_permissions_take_effect() {
        let outer_dir = posix_tempdir();
        // Make the outer directory world-traversable (but not writable by others) so that only
        // `run_dir` (`0o700`) stands between an unrelated local account and the pre-chmod socket.
        set_permissions(outer_dir.path(), Permissions::from_mode(0o755)).unwrap();

        let run_dir = outer_dir.path().join("service-run");
        let mut builder = DirBuilder::new();
        builder.mode(0o700);
        builder.create(&run_dir).unwrap();
        set_permissions(&run_dir, Permissions::from_mode(0o700)).unwrap();

        let sock_path = run_dir.join("app.sock");
        let mut hook_ran = false;

        let mut acceptor = UnixListener::new(sock_path.clone())
            .permissions(Some(Permissions::from_mode(0o600)))
            .try_bind_with_hook(|bound_path| {
                hook_ran = true;

                // 1) Simulate a maximally permissive `0000` umask during the window after
                //    `TokioUnixListener::bind` has started listening and before `set_permissions`
                //    applies `0o600`.
                set_permissions(bound_path, Permissions::from_mode(0o777)).unwrap();

                // 2) Verify socket and controlled parent directory modes during this window.
                let sock_meta = std::fs::symlink_metadata(bound_path).unwrap();
                assert!(sock_meta.file_type().is_socket());
                assert_eq!(sock_meta.mode() & 0o777, 0o777);

                let parent_meta = std::fs::symlink_metadata(&run_dir).unwrap();
                assert!(parent_meta.is_dir() && !parent_meta.file_type().is_symlink());
                assert_eq!(parent_meta.mode() & 0o777, 0o700);
                assert_eq!(parent_meta.mode() & 0o077, 0);

                // 3) Verify the service account itself CAN connect during the pre-chmod window.
                let mut service_probe = StdUnixStream::connect(bound_path).unwrap();
                service_probe.write_all(b"pre-chmod").unwrap();

                // 4) Verify an unrelated ordinary account CANNOT connect while the socket is
                //    still `0o777` before `set_permissions(0o600)` has taken effect.
                if let Some(target) = configured_unprivileged_ids() {
                    assert_unrelated_account_connect_denied(bound_path, target);
                }

                if !Uid::effective().is_root() {
                    // Verify POSIX DAC directory-search (`+x`) enforcement on a sibling directory
                    // whose traversal bit is absent (`0o000`), confirming the kernel blocks
                    // `connect(2)` to a `0o777` socket whenever directory search access is denied.
                    let blocked_dir = outer_dir.path().join("traversal-blocked");
                    let mut sibling_builder = DirBuilder::new();
                    sibling_builder.mode(0o700);
                    sibling_builder.create(&blocked_dir).unwrap();
                    let _restore = RestoreDirMode {
                        path: blocked_dir.clone(),
                        mode: 0o700,
                    };
                    let blocked_sock = blocked_dir.join("open.sock");
                    let _blocked_listener = StdUnixListener::bind(&blocked_sock).unwrap();
                    set_permissions(&blocked_sock, Permissions::from_mode(0o777)).unwrap();
                    set_permissions(&blocked_dir, Permissions::from_mode(0o000)).unwrap();

                    let err = StdUnixStream::connect(&blocked_sock).expect_err(
                        "directory without search (+x) permission must block connect to 0o777 socket",
                    );
                    assert_eq!(err.kind(), ErrorKind::PermissionDenied);
                }
            })
            .await
            .unwrap();

        assert!(hook_ran);

        // Post-bind configuration must have restricted the socket inode to `0o600`.
        let final_meta = std::fs::symlink_metadata(&sock_path).unwrap();
        assert!(final_meta.file_type().is_socket());
        assert_eq!(final_meta.mode() & 0o777, 0o600);

        // Drain and verify the service connection established during the pre-chmod hook.
        let Accepted {
            stream: mut pre_stream,
            ..
        } = acceptor.accept(None).await.unwrap();
        let mut pre_buf = [0u8; 9];
        pre_stream.read_exact(&mut pre_buf).await.unwrap();
        assert_eq!(&pre_buf, b"pre-chmod");

        // Verify end-to-end async read/write after final `0o600` permissions are active.
        let connect_path = sock_path.clone();
        let client_task = tokio::spawn(async move {
            let mut client = UnixStream::connect(connect_path).await.unwrap();
            client.write_i32(2026).await.unwrap();
            client.read_i32().await.unwrap()
        });

        let Accepted { mut stream, .. } = acceptor.accept(None).await.unwrap();
        assert_eq!(stream.read_i32().await.unwrap(), 2026);
        stream.write_i32(1231).await.unwrap();
        assert_eq!(client_task.await.unwrap(), 1231);
    }

    #[tokio::test]
    async fn failed_socket_configuration_only_removes_the_bound_socket() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("failed.sock");
        let first = TokioUnixListener::bind(&path).unwrap();
        let failure =
            || crate::Result::<()>::Err(std::io::Error::other("configuration failed").into());
        assert!(configure_bound_socket(&path, failure).is_err());
        assert!(!path.exists());
        drop(first);

        let _second = TokioUnixListener::bind(&path).unwrap();
        let result = configure_bound_socket(&path, || {
            std::fs::remove_file(&path).unwrap();
            std::fs::write(&path, b"replacement").unwrap();
            failure()
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
    }

    #[tokio::test]
    async fn cancelled_accept_resumes_unix_admission() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        use tokio::sync::{Notify, Semaphore};

        use crate::fuse::{FuseAction, FuseConfig, FusePolicy};

        struct Policy {
            calls: AtomicUsize,
            entered: Notify,
            proceed: Semaphore,
        }
        #[crate::async_trait]
        impl FusePolicy for Policy {
            async fn decide(&self, _: &FuseInfo) -> FuseAction {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.entered.notify_one();
                self.proceed.acquire().await.unwrap().forget();
                FuseAction::Accept(FuseConfig::disabled())
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("admission.sock");
        let mut acceptor = UnixListener::new(path.clone()).bind().await;
        let mut client = UnixStream::connect(&path).await.unwrap();
        client.write_u8(42).await.unwrap();
        let policy = Arc::new(Policy {
            calls: AtomicUsize::new(0),
            entered: Notify::new(),
            proceed: Semaphore::new(0),
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::select! {
                biased;
                _ = policy.entered.notified() => {},
                _ = acceptor.accept(Some(policy.clone())) => panic!("admission should wait"),
            }
        })
        .await
        .unwrap();
        policy.proceed.add_permits(1);
        let mut accepted = tokio::time::timeout(Duration::from_secs(3), acceptor.accept(None))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(accepted.fuse_config, Some(FuseConfig::disabled()));
        assert_eq!(policy.calls.load(Ordering::SeqCst), 1);
        assert_eq!(accepted.stream.read_u8().await.unwrap(), 42);
    }
}
