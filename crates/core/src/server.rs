//! Server module
use std::fmt::{self, Debug, Formatter};
use std::io::Result as IoResult;
use std::sync::Arc;
#[cfg(feature = "server-handle")]
use std::sync::atomic::{AtomicUsize, Ordering};

#[cfg(not(any(feature = "http1", feature = "http2", feature = "quinn")))]
compile_error!(
    "You have enabled `server` feature, it requires at least one of the following features: http1, http2, quinn."
);

#[cfg(feature = "http1")]
use hyper::server::conn::http1;
#[cfg(feature = "http2")]
use hyper::server::conn::http2;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
#[cfg(feature = "server-handle")]
use tokio::{
    sync::{
        Notify,
        mpsc::{UnboundedReceiver, UnboundedSender},
    },
    time::Duration,
};
#[cfg(feature = "server-handle")]
use tokio_util::sync::CancellationToken;

use crate::Service;
#[cfg(feature = "quinn")]
use crate::conn::quinn;
use crate::conn::{Accepted, Acceptor, Coupler, Holding, HttpBuilder};
use crate::fuse::{ArcFusePolicy, FuseConfig, FusePolicy};

fn handle_connection_join(result: Result<(), tokio::task::JoinError>) {
    if let Err(error) = result {
        tracing::error!(?error, "connection task failed");
    }
}

fn reap_finished_connections(connections: &mut JoinSet<()>) {
    while let Some(result) = connections.try_join_next() {
        handle_connection_join(result);
    }
}

#[cfg(feature = "server-handle")]
#[derive(Debug)]
struct ConnectionGuard {
    alive: Arc<AtomicUsize>,
    notify: Arc<Notify>,
    graceful_stop: CancellationToken,
}

#[cfg(feature = "server-handle")]
impl ConnectionGuard {
    fn new(alive: Arc<AtomicUsize>, notify: Arc<Notify>, graceful_stop: CancellationToken) -> Self {
        alive.fetch_add(1, Ordering::Release);
        Self {
            alive,
            notify,
            graceful_stop,
        }
    }
}

#[cfg(feature = "server-handle")]
impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        if self.alive.fetch_sub(1, Ordering::AcqRel) == 1 && self.graceful_stop.is_cancelled() {
            self.notify.notify_one();
        }
    }
}

cfg_feature! {
    #![feature ="server-handle"]
    /// Server handle is used to stop server.
    #[derive(Clone)]
    pub struct ServerHandle {
        tx_cmd: UnboundedSender<ServerCommand>,
    }
    impl Debug for ServerHandle {
        fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
            f.debug_struct("ServerHandle").finish()
        }
    }
}

#[cfg(feature = "server-handle")]
impl ServerHandle {
    /// Forcefully stops the server immediately, without waiting for in-flight
    /// requests to finish. The adjective parallels [`Self::stop_graceful`];
    /// reach for that one when you want a clean shutdown.
    pub fn stop_forceful(&self) {
        let _ = self.tx_cmd.send(ServerCommand::StopForceful);
    }

    /// Deprecated alias for [`Self::stop_forceful`].
    ///
    /// The old name reads awkwardly (`forcible` is an adjective for things
    /// that *can* be forced, not for the act of forcing, and it does not
    /// parallel the adjective in `stop_graceful`). Use [`stop_forceful`] for
    /// new code; this shim keeps existing callers compiling.
    ///
    /// [`stop_forceful`]: Self::stop_forceful
    #[deprecated(since = "0.94.0", note = "use `ServerHandle::stop_forceful` instead")]
    pub fn stop_forcible(&self) {
        self.stop_forceful();
    }

    /// Graceful stop server.
    ///
    /// Call this function will stop server after all connections are closed,
    /// allowing it to finish processing any ongoing requests before terminating.
    /// It ensures that all connections are closed properly and any resources are released.
    ///
    /// You can specify a timeout to force stop server.
    /// If `timeout` is `None`, it will wait until all connections are closed.
    ///
    /// This function gracefully stop the server, allowing it to finish processing any
    /// ongoing requests before terminating. It ensures that all connections are closed
    /// properly and any resources are released.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use salvo_core::prelude::*;
    ///
    /// #[tokio::main]
    /// async fn main() {
    ///     let acceptor = TcpListener::new("127.0.0.1:8698").bind().await;
    ///     let server = Server::new(acceptor);
    ///     let handle = server.handle();
    ///
    ///     // Graceful shutdown the server
    ///     tokio::spawn(async move {
    ///         tokio::time::sleep(std::time::Duration::from_secs(60)).await;
    ///         handle.stop_graceful(None);
    ///     });
    ///     server.serve(Router::new()).await;
    /// }
    /// ```
    pub fn stop_graceful(&self, timeout: impl Into<Option<Duration>>) {
        let _ = self
            .tx_cmd
            .send(ServerCommand::StopGraceful(timeout.into()));
    }
}

#[cfg(feature = "server-handle")]
enum ServerCommand {
    StopForceful,
    StopGraceful(Option<Duration>),
}

/// HTTP Server.
///
/// A `Server` is created to listen on a port, parse HTTP requests, and hand them off to a
/// [`Service`].
pub struct Server<A> {
    acceptor: A,
    builder: HttpBuilder,
    fuse_policy: Option<ArcFusePolicy>,
    /// Maximum number of concurrent connections; `None` means unlimited.
    max_connections: Option<usize>,
    #[cfg(feature = "server-handle")]
    tx_cmd: UnboundedSender<ServerCommand>,
    #[cfg(feature = "server-handle")]
    rx_cmd: UnboundedReceiver<ServerCommand>,
}

impl<A> Debug for Server<A> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Server").finish()
    }
}

impl<A: Acceptor + Send> Server<A> {
    /// Creates a new `Server` with an [`Acceptor`].
    ///
    /// # Example
    ///
    /// ```no_run
    /// use salvo_core::prelude::*;
    ///
    /// #[tokio::main]
    /// async fn main() {
    ///     let acceptor = TcpListener::new("127.0.0.1:8698").bind().await;
    ///     Server::new(acceptor);
    /// }
    /// ```
    pub fn new(acceptor: A) -> Self {
        Self::with_http_builder(acceptor, HttpBuilder::new())
    }

    /// Creates a new `Server` with an [`Acceptor`] and [`HttpBuilder`].
    pub fn with_http_builder(acceptor: A, builder: HttpBuilder) -> Self {
        #[cfg(feature = "server-handle")]
        let (tx_cmd, rx_cmd) = tokio::sync::mpsc::unbounded_channel();
        Self {
            acceptor,
            builder,
            fuse_policy: Some(Arc::new(FuseConfig::default())),
            max_connections: None,
            #[cfg(feature = "server-handle")]
            tx_cmd,
            #[cfg(feature = "server-handle")]
            rx_cmd,
        }
    }

    /// Sets a per-connection fuse policy, replacing the default.
    ///
    /// By default a server enables [`FuseConfig::default()`], the safe handshake + header
    /// timeouts. Use this to make admission decisions per connection.
    #[must_use]
    pub fn fuse_policy<F>(mut self, policy: F) -> Self
    where
        F: FusePolicy + Send + Sync + 'static,
    {
        self.fuse_policy = Some(Arc::new(policy));
        self
    }

    /// Uses the same fuse configuration for every accepted connection, replacing the default.
    ///
    /// A server defaults to [`FuseConfig::default()`] (handshake + header timeouts only); pass
    /// [`FuseConfig::strict()`] for the full set, or a `with_*`-built config to tune it.
    #[must_use]
    pub fn fuse_config(mut self, config: FuseConfig) -> Self {
        self.fuse_policy = Some(Arc::new(config));
        self
    }

    /// Disables connection fuse protection entirely.
    ///
    /// Removes even the default handshake and header timeouts. Prefer leaving the default on,
    /// or narrowing it with [`fuse_config`](Self::fuse_config), unless the connections are
    /// already protected elsewhere.
    #[must_use]
    pub fn disable_fuse(mut self) -> Self {
        self.fuse_policy = None;
        self
    }

    /// Limit the number of concurrent connections the server will handle.
    ///
    /// Once `max` connections are active, the accept loop stops accepting new
    /// connections (applying backpressure to the OS listen backlog) until an
    /// existing connection closes. This bounds memory and file-descriptor use
    /// under load or connection-exhaustion attacks. By default there is no limit.
    /// WebSocket sessions and registered protocol-upgrade tunnels keep their
    /// connection permit until the upgraded task finishes.
    #[must_use]
    pub fn max_connections(mut self, max: usize) -> Self {
        self.max_connections = Some(max);
        self
    }

    cfg_feature! {
        #![feature = "server-handle"]
        /// Get a [`ServerHandle`] to stop server.
        pub fn handle(&self) -> ServerHandle {
            ServerHandle {
                tx_cmd: self.tx_cmd.clone(),
            }
        }

        /// Forcefully stops the server immediately, without waiting for in-flight
        /// requests to finish. The adjective parallels [`Self::stop_graceful`];
        /// reach for that one when you want a clean shutdown.
        pub fn stop_forceful(&self) {
            let _ = self.tx_cmd.send(ServerCommand::StopForceful);
        }

        /// Deprecated alias for [`Self::stop_forceful`].
        #[deprecated(since = "0.94.0", note = "use `Server::stop_forceful` instead")]
        pub fn stop_forcible(&self) {
            self.stop_forceful();
        }

        /// Graceful stop server.
        ///
        /// Call this function will stop server after all connections are closed.
        /// You can specify a timeout to force stop server.
        /// If `timeout` is `None`, it will wait until all connections are closed.
        pub fn stop_graceful(&self, timeout: impl Into<Option<Duration>>) {
            let _ = self.tx_cmd.send(ServerCommand::StopGraceful(timeout.into()));
        }
    }

    /// Get holding information of this server.
    #[inline]
    pub fn holdings(&self) -> &[Holding] {
        self.acceptor.holdings()
    }

    cfg_feature! {
        #![feature = "http1"]
        /// Use this function to set http1 protocol.
        ///
        /// Note: `header_read_timeout` interacts with the fuse config. When the active
        /// [`FuseConfig::http1_header_timeout`](crate::fuse::FuseConfig::http1_header_timeout)
        /// is set (the on-by-default config sets it), it overrides any value set here; a value
        /// set here applies only under [`disable_fuse`](Self::disable_fuse) or a fuse config
        /// with that timeout left unset.
        ///
        /// Even then it only bounds Hyper's own header read, which begins *after* the initial
        /// HTTP/1-vs-HTTP/2 protocol-detection read. It does **not** bound that detection read,
        /// so a client that connects and sends nothing is not covered by it. To bound the
        /// detection read too — the full Slowloris protection — set
        /// [`FuseConfig::http1_header_timeout`], which is the single surface that governs both.
        pub fn http1_mut(&mut self) -> &mut http1::Builder {
            &mut self.builder.http1
        }
    }

    cfg_feature! {
        #![feature = "http2"]
        /// Use this function to set http2 protocol.
        pub fn http2_mut(&mut self) -> &mut http2::Builder<crate::rt::tokio::TokioExecutor> {
            &mut self.builder.http2
        }
    }

    cfg_feature! {
        #![feature = "quinn"]
        /// Use this function to set the HTTP/3 protocol.
        pub fn quinn_mut(&mut self) -> &mut quinn::Builder {
            &mut self.builder.quinn
        }
    }

    /// Serve a [`Service`].
    ///
    /// # Example
    ///
    /// ```no_run
    /// use salvo_core::prelude::*;
    /// #[handler]
    /// async fn hello() -> &'static str {
    ///     "Hello World"
    /// }
    ///
    /// #[tokio::main]
    /// async fn main() {
    ///     let acceptor = TcpListener::new("0.0.0.0:8698").bind().await;
    ///     let router = Router::new().get(hello);
    ///     Server::new(acceptor).serve(router).await;
    /// }
    /// ```
    #[inline]
    pub async fn serve<S>(self, service: S)
    where
        S: Into<Service> + Send,
    {
        self.try_serve(service)
            .await
            .expect("failed to call `Server::serve`");
    }

    /// Try to serve a [`Service`].
    ///
    /// Dropping the returned future cancels its accepted connection tasks.
    /// Use [`ServerHandle::stop_graceful`] to drain requests before it returns.
    #[cfg(feature = "server-handle")]
    #[allow(clippy::manual_async_fn)] //Fix: https://github.com/salvo-rs/salvo/issues/902
    pub fn try_serve<S>(self, service: S) -> impl Future<Output = IoResult<()>> + Send
    where
        S: Into<Service> + Send,
    {
        async move {
            let Self {
                mut acceptor,
                builder,
                fuse_policy,
                max_connections,
                mut rx_cmd,
                ..
            } = self;
            let alive_connections = Arc::new(AtomicUsize::new(0));
            let notify = Arc::new(Notify::new());
            let force_stop_token = CancellationToken::new();
            let graceful_stop_token = CancellationToken::new();
            let conn_semaphore = max_connections.map(|max| Arc::new(Semaphore::new(max)));

            #[cfg(not(feature = "quinn"))]
            let alt_svc_h3 = None;
            #[cfg(feature = "quinn")]
            let mut alt_svc_h3 = None;

            for holding in acceptor.holdings() {
                tracing::info!("listening {}", holding);

                #[cfg(feature = "quinn")]
                {
                    use crate::http::{HeaderValue, Version};

                    if builder.quinn.auto_alt_svc_header
                        && holding.http_versions.contains(&Version::HTTP_3)
                        && let Some(addr) = holding.local_addr.clone().into_std()
                    {
                        let port = addr.port();
                        alt_svc_h3 = Some(
                            format!(r#"h3=":{port}"; ma=2592000"#)
                                .parse::<HeaderValue>()
                                .expect("parsing alt-svc header should not fail"),
                        );
                    }
                }
            }

            let service: Arc<Service> = Arc::new(service.into());
            let builder = Arc::new(builder);
            // The serving future owns accepted connections. Dropping it cancels
            // them; a normal graceful stop still drains them before returning.
            let mut connections = JoinSet::new();
            // Apply a received stop command. Used from both the permit-acquire and the
            // accept `select!` so shutdown is observed even while saturated.
            macro_rules! handle_stop_command {
                ($cmd:expr) => {
                    match $cmd {
                        ServerCommand::StopGraceful(timeout) => {
                            graceful_stop_token.cancel();
                            if let Some(timeout) = timeout {
                                tracing::info!(
                                    timeout_in_seconds = timeout.as_secs_f32(),
                                    "initiate graceful stop server",
                                );
                                let force_stop_token = force_stop_token.clone();
                                tokio::spawn(async move {
                                    tokio::time::sleep(timeout).await;
                                    force_stop_token.cancel();
                                });
                            } else {
                                tracing::info!("initiate graceful stop server");
                            }
                        }
                        ServerCommand::StopForceful => {
                            tracing::info!("force stop server");
                            force_stop_token.cancel();
                        }
                    }
                };
            }
            loop {
                reap_finished_connections(&mut connections);
                // Acquire a connection permit before accepting (backpressure when at
                // `max_connections`). Race it against the stop channel so a *saturated*
                // server (no free permit) still observes shutdown instead of blocking
                // the accept loop forever in `acquire_owned`.
                let permit = if let Some(semaphore) = &conn_semaphore {
                    tokio::select! {
                        biased;
                        Some(cmd) = rx_cmd.recv() => {
                            handle_stop_command!(cmd);
                            break;
                        }
                        Some(result) = connections.join_next(), if !connections.is_empty() => {
                            handle_connection_join(result);
                            continue;
                        }
                        permit = semaphore.clone().acquire_owned() => {
                            Some(permit.expect("connection semaphore is never closed"))
                        }
                    }
                } else {
                    None
                };
                tokio::select! {
                    accepted = acceptor.accept(fuse_policy.clone()) => {
                        match accepted {
                            Ok(Accepted { coupler, stream, fuse_config, conn_ctrl, local_addr, remote_addr, http_scheme}) => {
                                // Account for every exit path, including task cancellation
                                // and panics while constructing or driving the connection.
                                let connection_guard = ConnectionGuard::new(
                                    alive_connections.clone(),
                                    notify.clone(),
                                    graceful_stop_token.clone(),
                                );
                                let upgrade_scope = conn_ctrl.upgrade_scope();
                                let service = service.clone();
                                let handler = service.hyper_handler(
                                    local_addr,
                                    remote_addr,
                                    http_scheme,
                                    fuse_config,
                                    conn_ctrl,
                                    alt_svc_h3.clone(),
                                );
                                let builder = builder.clone();

                                let force_stop_token = force_stop_token.clone();
                                let graceful_stop_token = graceful_stop_token.clone();

                                connections.spawn(async move {
                                    // Hold the permit for the connection's lifetime; it is
                                    // released back to the semaphore when this task ends.
                                    let _permit = permit;
                                    let _connection_guard = connection_guard;
                                    let conn = coupler.couple(stream, handler, builder, Some(graceful_stop_token.clone()));
                                    upgrade_scope.run(conn, force_stop_token.cancelled()).await;
                                });
                            },
                            Err(e) => {
                                tracing::error!(error = ?e, "accept connection failed");
                                // Back off briefly so a persistent accept error
                                // (e.g. `EMFILE` when out of file descriptors) does
                                // not spin this loop at 100% CPU and flood the logs.
                                tokio::time::sleep(Duration::from_millis(10)).await;
                            }
                        }
                    }
                    Some(cmd) = rx_cmd.recv() => {
                        handle_stop_command!(cmd);
                        break;
                    },
                    Some(result) = connections.join_next(), if !connections.is_empty() => {
                        handle_connection_join(result);
                    },
                }
            }

            if !force_stop_token.is_cancelled() && alive_connections.load(Ordering::Acquire) > 0 {
                tracing::info!(
                    "wait for {} connections to close.",
                    alive_connections.load(Ordering::Acquire)
                );
                // Re-check in a loop and also wake on a force-stop: a connection that
                // ignores `force_stop_token` would otherwise never decrement the count,
                // so a single `notify.notified().await` could hang shutdown forever.
                while !force_stop_token.is_cancelled()
                    && alive_connections.load(Ordering::Acquire) > 0
                {
                    tokio::select! {
                        Some(cmd) = rx_cmd.recv() => handle_stop_command!(cmd),
                        _ = notify.notified() => {}
                        _ = force_stop_token.cancelled() => break,
                    }
                }
            }

            // A force stop wakes each connection scope, which cancels and joins
            // its upgraded tasks before its capacity/accounting guards drop.
            while let Some(result) = connections.join_next().await {
                if let Err(error) = result {
                    tracing::error!(?error, "connection task failed");
                }
            }
            tracing::info!("server stopped");
            Ok(())
        }
    }
    /// Try to serve a [`Service`].
    ///
    /// Dropping this future also cancels its accepted connection tasks.
    #[cfg(not(feature = "server-handle"))]
    pub async fn try_serve<S>(self, service: S) -> IoResult<()>
    where
        S: Into<Service> + Send,
    {
        let Self {
            mut acceptor,
            builder,
            fuse_policy,
            max_connections,
            ..
        } = self;
        let conn_semaphore = max_connections.map(|max| Arc::new(Semaphore::new(max)));

        #[cfg(not(feature = "quinn"))]
        let alt_svc_h3 = None;
        #[cfg(feature = "quinn")]
        let mut alt_svc_h3 = None;

        for holding in acceptor.holdings() {
            tracing::info!("listening {}", holding);

            #[cfg(feature = "quinn")]
            {
                use crate::http::{HeaderValue, Version};

                if builder.quinn.auto_alt_svc_header
                    && holding.http_versions.contains(&Version::HTTP_3)
                    && let Some(addr) = holding.local_addr.clone().into_std()
                {
                    let port = addr.port();
                    alt_svc_h3 = Some(
                        format!(r#"h3=":{port}"; ma=2592000"#)
                            .parse::<HeaderValue>()
                            .expect("parsing alt-svc header should not fail"),
                    );
                }
            }
        }

        let service: Arc<Service> = Arc::new(service.into());
        let builder = Arc::new(builder);
        let mut connections = JoinSet::new();
        loop {
            reap_finished_connections(&mut connections);
            // Acquire a connection permit before accepting (backpressure when at
            // `max_connections`). There is no graceful-stop channel in this build,
            // so race only against completed connection tasks.
            let permit = match &conn_semaphore {
                Some(semaphore) => tokio::select! {
                    Some(result) = connections.join_next(), if !connections.is_empty() => {
                        handle_connection_join(result);
                        continue;
                    }
                    permit = semaphore.clone().acquire_owned() => {
                        Some(permit.expect("connection semaphore is never closed"))
                    }
                },
                None => None,
            };
            tokio::select! {
                accepted = acceptor.accept(fuse_policy.clone()) => match accepted {
                    Ok(Accepted {
                        coupler,
                        stream,
                        fuse_config,
                        conn_ctrl,
                        local_addr,
                        remote_addr,
                        http_scheme,
                        ..
                    }) => {
                        let upgrade_scope = conn_ctrl.upgrade_scope();
                        let service = service.clone();
                        let handler = service.hyper_handler(
                            local_addr,
                            remote_addr,
                            http_scheme,
                            fuse_config,
                            conn_ctrl,
                            alt_svc_h3.clone(),
                        );
                        let builder = builder.clone();

                        connections.spawn(async move {
                            let _permit = permit;
                            let conn = coupler.couple(stream, handler, builder, None);
                            upgrade_scope.run(conn, std::future::pending::<()>()).await;
                        });
                    }
                    Err(e) => {
                        tracing::error!(error = ?e, "accept connection failed");
                        // Back off briefly so a persistent accept error (e.g. `EMFILE`
                        // when the process is out of file descriptors) does not spin
                        // this loop at 100% CPU and flood the logs.
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                },
                Some(result) = connections.join_next(), if !connections.is_empty() => {
                    handle_connection_join(result);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde::Serialize;

    use crate::prelude::*;
    use crate::test::{ResponseExt, TestClient};

    #[cfg(all(feature = "server-handle", feature = "http1"))]
    #[tokio::test]
    async fn graceful_stop_finishes_after_connection_panic() {
        use std::time::Duration;

        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        use crate::conn::Acceptor;

        #[handler]
        async fn panicking() {
            panic!("intentional connection panic");
        }

        let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
        let addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();
        let server = Server::new(acceptor);
        let handle = server.handle();
        let mut task = tokio::spawn(server.try_serve(Router::new().goal(panicking)));
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut received = Vec::new();
        let _closed =
            tokio::time::timeout(Duration::from_secs(2), client.read_to_end(&mut received))
                .await
                .expect("panicked connection should close");
        drop(client);
        handle.stop_graceful(None);
        let result = tokio::time::timeout(Duration::from_secs(2), &mut task).await;
        task.abort();
        result
            .expect("panicked connections must not stall graceful stop")
            .unwrap()
            .unwrap();
    }

    #[cfg(all(feature = "server-handle", feature = "http1"))]
    #[tokio::test]
    async fn forceful_stop_interrupts_graceful_drain() {
        use std::sync::OnceLock;
        use std::time::Duration;

        use tokio::io::AsyncWriteExt;
        use tokio::sync::Notify;

        use crate::conn::Acceptor;

        static STARTED: OnceLock<Notify> = OnceLock::new();
        #[handler]
        async fn parked() {
            STARTED.get_or_init(Notify::new).notify_one();
            std::future::pending::<()>().await;
        }

        let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
        let addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();
        let server = Server::new(acceptor);
        let handle = server.handle();
        let mut task = tokio::spawn(server.try_serve(Router::new().goal(parked)));
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        tokio::time::timeout(
            Duration::from_secs(2),
            STARTED.get_or_init(Notify::new).notified(),
        )
        .await
        .expect("handler should start");
        // Both commands are queued before yielding on this current-thread runtime.
        handle.stop_graceful(None);
        handle.stop_forceful();
        let result = tokio::time::timeout(Duration::from_secs(2), &mut task).await;
        task.abort();
        result
            .expect("forceful stop must interrupt graceful drain")
            .unwrap()
            .unwrap();
        drop(client);
    }

    #[tokio::test]
    async fn test_server() {
        #[handler]
        async fn hello() -> Result<&'static str, ()> {
            Ok("Hello World")
        }
        #[handler]
        async fn json(res: &mut Response) {
            #[derive(Serialize, Debug)]
            struct User {
                name: String,
            }
            res.render(Json(User {
                name: "jobs".into(),
            }));
        }
        let router = Router::new()
            .get(hello)
            .push(Router::with_path("json").get(json));
        let service = Service::new(router);

        let base_url = "http://127.0.0.1:8698";
        let result = TestClient::get(base_url)
            .send(&service)
            .await
            .take_string()
            .await
            .unwrap();
        assert_eq!(result, "Hello World");

        let result = TestClient::get(format!("{base_url}/json"))
            .send(&service)
            .await
            .take_string()
            .await
            .unwrap();
        assert_eq!(result, r#"{"name":"jobs"}"#);

        let result = TestClient::get(format!("{base_url}/not_exist"))
            .send(&service)
            .await
            .take_string()
            .await
            .unwrap();
        assert!(result.contains("Not Found"));
        let result = TestClient::get(format!("{base_url}/not_exist"))
            .add_header("accept", "application/json", true)
            .send(&service)
            .await
            .take_string()
            .await
            .unwrap();
        #[cfg(feature = "catcher-json")]
        assert!(result.contains(r#""code":404"#));
        #[cfg(not(feature = "catcher-json"))]
        assert!(result.contains("Not Found"));
        let result = TestClient::get(format!("{base_url}/not_exist"))
            .add_header("accept", "text/plain", true)
            .send(&service)
            .await
            .take_string()
            .await
            .unwrap();
        assert!(result.contains("code: 404"));
        let result = TestClient::get(format!("{base_url}/not_exist"))
            .add_header("accept", "application/xml", true)
            .send(&service)
            .await
            .take_string()
            .await
            .unwrap();
        #[cfg(feature = "catcher-xml")]
        assert!(result.contains("<code>404</code>"));
        #[cfg(not(feature = "catcher-xml"))]
        assert!(result.contains("Not Found"));
    }

    #[cfg(feature = "server-handle")]
    #[tokio::test]
    async fn handler_abort_discards_the_response() {
        use std::time::Duration;

        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        use crate::conn::Acceptor;

        #[handler]
        async fn abort(res: &mut Response, conn: &mut ConnCtrl) {
            conn.abort();
            res.body("must not be sent");
        }

        let acceptor = crate::conn::TcpListener::new("127.0.0.1:0").bind().await;
        let addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();
        let server = Server::new(acceptor);
        let handle = server.handle();
        let server_task = tokio::spawn(server.try_serve(Router::new().goal(abort)));

        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut received = Vec::new();
        tokio::time::timeout(Duration::from_secs(1), client.read_to_end(&mut received))
            .await
            .expect("aborted connection should close promptly")
            .unwrap();

        assert!(
            received.is_empty(),
            "an aborted connection must not send an HTTP response"
        );

        handle.stop_forceful();
        server_task.await.unwrap().unwrap();
    }

    #[cfg(feature = "server-handle")]
    #[tokio::test]
    async fn graceful_stop_stays_abortable_when_a_handler_aborts() {
        use std::sync::OnceLock;
        use std::time::Duration;

        use tokio::io::AsyncWriteExt;
        use tokio::sync::Notify;

        use crate::conn::Acceptor;

        // Lets the test hold the handler in-flight until the server is mid graceful-drain.
        static STARTED: OnceLock<Notify> = OnceLock::new();
        static GO: OnceLock<Notify> = OnceLock::new();
        fn started() -> &'static Notify {
            STARTED.get_or_init(Notify::new)
        }
        fn go() -> &'static Notify {
            GO.get_or_init(Notify::new)
        }

        #[handler]
        async fn block_then_abort(res: &mut Response, conn: &mut ConnCtrl) {
            started().notify_one();
            go().notified().await;
            conn.abort();
            res.body("must not be sent");
        }

        let acceptor = crate::conn::TcpListener::new("127.0.0.1:0").bind().await;
        let addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();
        let server = Server::new(acceptor);
        let handle = server.handle();
        let server_task = tokio::spawn(server.try_serve(Router::new().goal(block_then_abort)));

        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();

        // Keep the request in-flight so graceful shutdown drains an active connection.
        tokio::time::timeout(Duration::from_secs(1), started().notified())
            .await
            .expect("handler should start");

        // Server-wide graceful shutdown; let the serve loop enter the drain path first.
        handle.stop_graceful(None);
        tokio::time::sleep(Duration::from_millis(200)).await;

        // The handler now aborts and its service future parks forever. The drain path must
        // still observe the abort and drop the connection, or the server never stops.
        go().notify_one();

        tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("graceful stop must finish even when a handler aborts mid-drain")
            .unwrap()
            .unwrap();
        drop(client);
    }

    #[cfg(feature = "server-handle")]
    #[tokio::test]
    async fn test_server_handle_stop() {
        use std::time::Duration;

        use tokio::time::timeout;

        // Test forcible stop
        let acceptor = crate::conn::TcpListener::new("127.0.0.1:5802").bind().await;
        let server = Server::new(acceptor);
        let handle = server.handle();
        let server_task = tokio::spawn(server.try_serve(Router::new()));

        // Give server a moment to start
        tokio::time::sleep(Duration::from_millis(50)).await;

        handle.stop_forceful();

        let result = timeout(Duration::from_secs(1), server_task).await;
        assert!(
            result.is_ok(),
            "Server should stop forcibly within 1 second."
        );
        let server_result = result.unwrap();
        assert!(server_result.is_ok(), "Server task should not panic.");
        assert!(
            server_result.unwrap().is_ok(),
            "try_serve should return Ok."
        );

        // Test graceful stop
        let acceptor = crate::conn::TcpListener::new("127.0.0.1:5803").bind().await;
        let server = Server::new(acceptor);
        let handle = server.handle();
        let server_task = tokio::spawn(server.try_serve(Router::new()));

        // Give server a moment to start
        tokio::time::sleep(Duration::from_millis(50)).await;

        handle.stop_graceful(None);

        let result = timeout(Duration::from_secs(1), server_task).await;
        assert!(
            result.is_ok(),
            "Server should stop gracefully within 1 second."
        );
        let server_result = result.unwrap();
        assert!(server_result.is_ok(), "Server task should not panic.");
        assert!(
            server_result.unwrap().is_ok(),
            "try_serve should return Ok."
        );
    }

    #[cfg(feature = "server-handle")]
    #[tokio::test]
    async fn test_server_max_connections_stops_while_saturated() {
        use std::time::Duration;

        use tokio::io::AsyncWriteExt;
        use tokio::time::timeout;

        use crate::conn::Acceptor;

        // A long-lived handler so the single allowed connection stays open and the
        // accept loop is parked in `acquire_owned` with no free permit.
        #[handler]
        async fn slow() {
            tokio::time::sleep(Duration::from_secs(30)).await;
        }

        let acceptor = crate::conn::TcpListener::new("127.0.0.1:0").bind().await;
        let addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();
        let server = Server::new(acceptor).max_connections(1);
        let handle = server.handle();
        let server_task = tokio::spawn(server.try_serve(Router::new().goal(slow)));

        // Saturate the single permit: open a connection and send a request that the
        // slow handler keeps busy, so no permit is free.
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;

        // Force stop must break the accept loop even though it is saturated.
        handle.stop_forceful();
        let result = timeout(Duration::from_secs(2), server_task).await;
        assert!(
            result.is_ok(),
            "saturated connection-limited server must still force-stop"
        );
        assert!(
            result.unwrap().unwrap().is_ok(),
            "try_serve should return Ok"
        );
        drop(stream);
    }

    #[test]
    fn test_regression_209() {
        #[cfg(feature = "native-tls")]
        let _: &dyn Send = &async {
            use crate::conn::native_tls::NativeTlsConfig;

            let identity = if cfg!(target_os = "macos") {
                include_bytes!("../certs/identity-legacy.p12").to_vec()
            } else {
                include_bytes!("../certs/identity.p12").to_vec()
            };
            let acceptor = TcpListener::new("127.0.0.1:0")
                .native_tls(NativeTlsConfig::new().pkcs12(identity).password("mypass"))
                .bind()
                .await;
            Server::new(acceptor).serve(Router::new()).await;
        };
        #[cfg(feature = "openssl")]
        let _: &dyn Send = &async {
            use crate::conn::openssl::{Keycert, OpensslConfig};

            let acceptor = TcpListener::new("127.0.0.1:0")
                .openssl(OpensslConfig::new(
                    Keycert::new()
                        .key_from_path("certs/key.pem")
                        .unwrap()
                        .cert_from_path("certs/cert.pem")
                        .unwrap(),
                ))
                .bind()
                .await;
            Server::new(acceptor).serve(Router::new()).await;
        };
        #[cfg(feature = "rustls")]
        let _: &dyn Send = &async {
            use crate::conn::rustls::{Keycert, RustlsConfig};

            let acceptor = TcpListener::new("127.0.0.1:0")
                .rustls(RustlsConfig::new(
                    Keycert::new()
                        .key_from_path("certs/key.pem")
                        .unwrap()
                        .cert_from_path("certs/cert.pem")
                        .unwrap(),
                ))
                .bind()
                .await;
            Server::new(acceptor).serve(Router::new()).await;
        };
        #[cfg(feature = "quinn")]
        let _: &dyn Send = &async {
            use crate::conn::rustls::{Keycert, RustlsConfig};

            let cert = include_bytes!("../certs/cert.pem").to_vec();
            let key = include_bytes!("../certs/key.pem").to_vec();
            let config =
                RustlsConfig::new(Keycert::new().cert(cert.as_slice()).key(key.as_slice()));
            let listener = TcpListener::new(("127.0.0.1", 2048)).rustls(config.clone());
            let acceptor = QuinnListener::new(config, ("127.0.0.1", 2048))
                .join(listener)
                .bind()
                .await;
            Server::new(acceptor).serve(Router::new()).await;
        };
        let _: &dyn Send = &async {
            let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 6878));
            let acceptor = TcpListener::new(addr).bind().await;
            Server::new(acceptor).serve(Router::new()).await;
        };
        #[cfg(all(feature = "unix", unix))]
        let _: &dyn Send = &async {
            use crate::conn::UnixListener;

            let sock_file = "/tmp/test-salvo.sock";
            let acceptor = UnixListener::new(sock_file).bind().await;
            Server::new(acceptor).serve(Router::new()).await;
        };
    }

    #[cfg(all(feature = "server-handle", feature = "http1"))]
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn idle_server_reaps_completed_connection_tasks_without_new_arrivals() {
        use std::time::Duration;

        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        use crate::conn::Acceptor;

        #[handler]
        async fn panic_handler() {
            panic!("boom on first connection");
        }

        let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
        let addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();
        let server = Server::new(acceptor);
        let handle = server.handle();
        let server_task = tokio::spawn(server.try_serve(Router::new().get(panic_handler)));

        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        // Wait until the server reads the request, panics inside the handler, and drops
        // the server-side stream before dropping `client` (avoiding an early TCP RST
        // before hyper reads the request under heavy CI load).
        let mut sink = [0u8; 16];
        let _ = tokio::time::timeout(Duration::from_secs(2), client.read(&mut sink)).await;
        drop(client);

        // Without sending a second connection or stopping the server, the accept loop
        // must reap the finished task via `connections.join_next()`.
        tokio::time::timeout(Duration::from_secs(2), async {
            while !logs_contain("connection task failed") {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("idle server should reap finished connection task promptly");

        handle.stop_forceful();
        server_task.await.unwrap().unwrap();
    }
}
