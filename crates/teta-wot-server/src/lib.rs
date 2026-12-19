//! The `teta-wot` server: Things, the HTTP binding, and their lifecycle.
//!
//! [`ThingServer`] puts a [`Runtime`] behind the HTTP binding and runs it:
//!
//! 1. **create:** the builder instantiates each Thing's definition and the
//!    routes (in Phase 5, from a configuration file);
//! 2. **start:** the Things start in order: their devices open, then
//!    [`Thing::start`] runs. A failure stops what has started, is logged,
//!    and is returned as [`ServeError::Startup`];
//! 3. **serve** until the shutdown signal;
//! 4. **shut down**: stop accepting connections and let requests
//!    in progress finish, cancel unfinished invocations, wait up to the grace
//!    period for both, then stop the Things in reverse order and close their
//!    devices.
//!
//! [`shutdown_signal`] is the default signal: Ctrl-C, Ctrl-Break, closing
//! the console window, logging off or shutting down on Windows (Ctrl-C
//! elsewhere). A Windows service (Phase 10) passes its own stop signal to
//! [`ThingServer::serve_with`].

use std::convert::Infallible;
use std::fmt::Debug;
use std::future::{Future, IntoFuture};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::Request;
use axum::response::IntoResponse;
use axum::routing::Route;
use axum::serve::Listener;
use teta_wot_core::{
    BuildError, FromConfig, Runtime, RuntimeBuilder, SlotSelection, StartupError, Thing,
};
use teta_wot_http::{Cors, Hosts, HttpOptions, RouteError};
use tokio::net::TcpListener;
use tower::{Layer, Service};

#[cfg(feature = "testing")]
pub mod testing;
#[cfg(feature = "tls")]
pub mod tls;

pub mod cli;
mod config;
#[cfg(feature = "mdns")]
mod mdns;
mod registry;
#[cfg(all(windows, feature = "windows-service"))]
pub mod service;

pub use config::{
    ConfigError, RESERVED_CONFIG_THING_NAMES, SecurityConfig, ServerConfig, ThingConfig,
};
#[cfg(feature = "mdns")]
pub use mdns::{DIRECTORY_SERVICE_TYPE, WOT_SERVICE_TYPE};
pub use registry::{ThingRegistry, normalise as normalise_class_name};
pub use teta_wot_http::{
    Access, Auth, Authenticator, Authorizer, Operation, Rejection, Security, ShutdownToken,
    WireProfile,
};

/// The default time to wait for requests and invocations to finish on shutdown.
pub const DEFAULT_SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// A server can't be built.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ServerBuildError {
    /// A Thing or its definition is invalid.
    #[error(transparent)]
    Runtime(#[from] BuildError),
    /// The routes can't be built.
    #[error(transparent)]
    Routes(#[from] RouteError),
}

/// A server failed while running.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ServeError {
    /// A Thing failed to start (`startup_failure`).
    #[error(transparent)]
    Startup(#[from] StartupError),
    /// Binding or serving failed.
    #[error("the server failed: {0}")]
    Io(#[from] std::io::Error),
}

/// Builds a [`ThingServer`].
#[must_use]
#[derive(Debug)]
pub struct ThingServerBuilder {
    runtime: RuntimeBuilder,
    http: HttpOptions,
    grace: Duration,
    mdns: bool,
    routes: Router,
    wrap: Wrap,
    shutdown: ShutdownToken,
}

/// The layers added with [`ThingServerBuilder::layer`], as one function.
struct Wrap(Box<dyn FnOnce(Router) -> Router + Send>);

impl Debug for Wrap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Wrap(..)")
    }
}

impl ThingServerBuilder {
    /// Merges the application's own routes into the server, in front of the
    /// Things' routes.
    ///
    /// - A request whose path they match goes to them, whatever its method;
    ///   every other request goes to the Things.
    /// - They get the server's credentials check
    ///   ([`security`](Self::security)), CORS, the layers added with
    ///   [`layer`](Self::layer), and the graceful shutdown.
    /// - A handler that holds a connection open watches the
    ///   [`ShutdownToken`] (an extractor).
    /// - They must not have a fallback.
    pub fn merge(mut self, routes: Router) -> Self {
        self.routes = self.routes.merge(routes);
        self
    }

    /// Adds a layer around every route, the Things' and the merged ones,
    /// inside CORS. A layer added later wraps the ones added before it.
    pub fn layer<L>(mut self, layer: L) -> Self
    where
        L: Layer<Route> + Clone + Send + Sync + 'static,
        L::Service: Service<Request> + Clone + Send + Sync + 'static,
        <L::Service as Service<Request>>::Response: IntoResponse + 'static,
        <L::Service as Service<Request>>::Error: Into<Infallible> + 'static,
        <L::Service as Service<Request>>::Future: Send + 'static,
    {
        let inner = self.wrap.0;
        self.wrap = Wrap(Box::new(move |all| inner(all).layer(layer)));
        self
    }

    /// The token that completes when the server starts shutting down, for
    /// merged routes to watch. Handlers can also take it as an extractor.
    pub fn shutdown_token(&self) -> ShutdownToken {
        self.shutdown.clone()
    }

    /// Adds a Thing under `name`.
    pub fn thing<T: Thing>(mut self, name: impl Into<String>, thing: T) -> Self {
        self.runtime = self.runtime.thing(name, thing);
        self
    }

    /// Adds a Thing that is already shared.
    pub fn thing_arc<T: Thing>(mut self, name: impl Into<String>, thing: Arc<T>) -> Self {
        self.runtime = self.runtime.thing_arc(name, thing);
        self
    }

    /// Adds a Thing built from its configuration (its `kwargs`), which is
    /// deserialised into `T::Config` when the server is built.
    pub fn thing_from_config<T: FromConfig>(
        mut self,
        name: impl Into<String>,
        kwargs: serde_json::Value,
    ) -> Self {
        self.runtime = self.runtime.thing_from_config::<T>(name, kwargs);
        self
    }

    /// Adds a Thing built from a configuration file entry's `args` and
    /// `kwargs` (see `RuntimeBuilder::thing_from_args`).
    pub fn thing_from_args<T: FromConfig>(
        mut self,
        name: impl Into<String>,
        args: Vec<serde_json::Value>,
        kwargs: serde_json::Map<String, serde_json::Value>,
    ) -> Self {
        self.runtime = self.runtime.thing_from_args::<T>(name, args, kwargs);
        self
    }

    /// Overrides where a Thing's slots connect (the configuration's
    /// `thing_slots`).
    pub fn thing_slots(
        mut self,
        thing: impl Into<String>,
        slots: impl IntoIterator<Item = (String, SlotSelection)>,
    ) -> Self {
        self.runtime = self.runtime.thing_slots(thing, slots);
        self
    }

    /// Registers a shared service, for `Dep<T>` action parameters.
    pub fn service<T: ?Sized + Send + Sync + 'static>(mut self, service: Arc<T>) -> Self {
        self.runtime = self.runtime.service(service);
        self
    }

    /// Sets the application configuration that Things can read.
    pub fn application_config(mut self, config: serde_json::Value) -> Self {
        self.runtime = self.runtime.application_config(config);
        self
    }

    /// Persists settings in `folder`.
    pub fn settings_folder(mut self, folder: impl Into<std::path::PathBuf>) -> Self {
        self.runtime = self.runtime.settings_folder(folder);
        self
    }

    /// The level of the "Global lock was busy" log line.
    pub fn global_lock_log_level(mut self, level: tracing::Level) -> Self {
        self.runtime = self.runtime.global_lock_log_level(level);
        self
    }

    /// Serves every route under a prefix such as `/api/v1`.
    pub fn api_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.http.api_prefix = prefix.into();
        self
    }

    /// Enables the global lock (off by default).
    pub fn global_lock(mut self, enabled: bool) -> Self {
        self.runtime = self.runtime.global_lock(enabled);
        self
    }

    /// The server ID used in TD `id`s (by default the computer's name).
    pub fn server_id(mut self, id: impl Into<String>) -> Self {
        self.http.server_id = id.into();
        self
    }

    /// The API's title and version, in the OpenAPI document and the docs
    /// pages (`teta-wot` and its version by default).
    pub fn api_info(mut self, title: impl Into<String>, version: impl Into<String>) -> Self {
        self.http.api_title = title.into();
        self.http.api_version = version.into();
        self
    }

    /// Authenticates requests with the application's own authenticator, in
    /// place of [`security`](Self::security). TDs, discovery and the docs
    /// stay public.
    pub fn authenticator(mut self, authenticator: impl Authenticator) -> Self {
        self.http.auth = std::mem::take(&mut self.http.auth).authenticator(authenticator);
        self
    }

    /// Authorises each request: what kind it is, for which Thing and
    /// affordance, and whether it changes state. Refusals are `403`s.
    pub fn authorizer(mut self, authorizer: impl Authorizer) -> Self {
        self.http.auth = std::mem::take(&mut self.http.auth).authorizer(authorizer);
        self
    }

    /// How long shutdown waits for requests and invocations (5 s by default).
    pub fn shutdown_grace(mut self, grace: Duration) -> Self {
        self.grace = grace;
        self
    }

    /// The wire profile: TetaThing's behaviour (the default), or the W3C WoT
    /// HTTP Profiles'.
    pub fn wire_profile(mut self, profile: WireProfile) -> Self {
        self.http.profile = profile;
        self
    }

    /// Requires credentials for every interaction, and describes them in the
    /// TDs. TDs, discovery and the docs stay public.
    pub fn security(mut self, security: Security) -> Self {
        self.http.security = Some(security);
        self
    }

    /// Which web pages may use the server from a browser, by their origin:
    /// [`Cors::any_origin`], the default, or only those
    /// [`Cors::origins`] lists, and the server's own.
    pub fn cors(mut self, cors: Cors) -> Self {
        self.http.cors = cors;
        self
    }

    /// Which `Host` a request may name: [`Hosts::any`], the default,
    /// [`Hosts::loopback`] for a server bound to loopback, or the names
    /// [`Hosts::only`] lists. Any other is answered `421`.
    pub fn hosts(mut self, hosts: Hosts) -> Self {
        self.http.hosts = hosts;
        self
    }

    /// Advertises the server on the local network with DNS-SD over mDNS, as
    /// a TD Directory. Needs the `mdns` feature; without it, a
    /// warning is logged when the server starts.
    pub fn mdns(mut self, enabled: bool) -> Self {
        self.mdns = enabled;
        self
    }

    /// Builds the Things and the routes.
    pub fn build(self) -> Result<ThingServer, ServerBuildError> {
        let runtime = Arc::new(self.runtime.build()?);
        let advertise = self.mdns.then(|| self.http.server_id.clone());
        let router = teta_wot_http::router_with(
            Arc::clone(&runtime),
            self.http,
            self.routes,
            self.wrap.0,
            self.shutdown.clone(),
        )?;
        Ok(ThingServer {
            runtime,
            router,
            grace: self.grace,
            advertise,
            shutdown: self.shutdown,
        })
    }
}

/// Things served over HTTP.
pub struct ThingServer {
    runtime: Arc<Runtime>,
    router: Router,
    grace: Duration,
    /// The DNS-SD instance name to advertise, if any.
    advertise: Option<String>,
    shutdown: ShutdownToken,
}

impl std::fmt::Debug for ThingServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ThingServer")
            .field("runtime", &self.runtime)
            .field("grace", &self.grace)
            .finish_non_exhaustive()
    }
}

impl ThingServer {
    /// Starts building a server from a configuration: its Things
    /// (built by the registry from their `cls`, `args` and `kwargs`, with
    /// their `thing_slots`), settings folder (by default `./settings`), API
    /// prefix, global lock and application configuration. The builder can
    /// still be changed, for example to add services, before `build`.
    pub fn from_config(
        config: &ServerConfig,
        registry: &ThingRegistry,
    ) -> Result<ThingServerBuilder, ConfigError> {
        for key in &config.ignored_keys {
            tracing::warn!("the configuration key `{key}` isn't used, and is ignored");
        }
        let mut builder = ThingServer::builder()
            .api_prefix(config.api_prefix.clone())
            .global_lock(config.enable_global_lock)
            .global_lock_log_level(config.global_lock_log_level)
            .settings_folder(config.settings_folder_or_default());
        if let Some(application) = &config.application_config {
            builder = builder.application_config(application.clone());
        }
        if let Some(id) = &config.server_id {
            builder = builder.server_id(id.clone());
        }
        if let Some(profile) = config.wire_profile {
            builder = builder.wire_profile(profile);
        }
        if let Some(security) = &config.security {
            builder = builder.security(security.resolve()?);
        }
        builder = builder.mdns(config.mdns);
        let mut errors = Vec::new();
        for (name, thing) in &config.things {
            if !registry.contains(&thing.cls) {
                errors.push((
                    format!("things.{name}.cls"),
                    format!(
                        "No Thing type is registered as '{}'. Registered: {}",
                        thing.cls,
                        registry.names().join(", ")
                    ),
                ));
                continue;
            }
            builder = registry
                .add(
                    builder,
                    name,
                    &thing.cls,
                    thing.args.clone(),
                    thing.kwargs.clone(),
                )
                .expect("checked above");
            if !thing.thing_slots.is_empty() {
                builder = builder.thing_slots(
                    name.clone(),
                    thing
                        .thing_slots
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone())),
                );
            }
        }
        if errors.is_empty() {
            Ok(builder)
        } else {
            Err(ConfigError { errors })
        }
    }

    /// Starts building a server.
    pub fn builder() -> ThingServerBuilder {
        ThingServerBuilder {
            runtime: Runtime::builder(),
            http: HttpOptions::default(),
            grace: DEFAULT_SHUTDOWN_GRACE,
            mdns: false,
            routes: Router::new(),
            wrap: Wrap(Box::new(|all| all)),
            shutdown: ShutdownToken::new(),
        }
    }

    /// The runtime: Things, invocations, broker, lock.
    pub fn runtime(&self) -> &Arc<Runtime> {
        &self.runtime
    }

    /// The HTTP routes, as an axum router.
    pub fn router(&self) -> Router {
        self.router.clone()
    }

    /// The shutdown grace period.
    pub fn shutdown_grace(&self) -> Duration {
        self.grace
    }

    /// Binds `addr` and serves until [`shutdown_signal`].
    pub async fn serve(self, addr: SocketAddr) -> Result<(), ServeError> {
        let listener = TcpListener::bind(addr).await?;
        self.serve_with(listener, shutdown_signal()).await
    }

    /// The token that completes when the server starts shutting down.
    pub fn shutdown_token(&self) -> ShutdownToken {
        self.shutdown.clone()
    }

    /// Starts the Things, serves on `listener` until `shutdown` completes,
    /// then shuts down (see the crate documentation).
    pub async fn serve_with(
        self,
        listener: TcpListener,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), ServeError> {
        let instance = self.advertise.clone();
        self.serve_on(listener, shutdown, |listener| {
            let location = listener.local_addr().map(|addr| format!("http://{addr}"));
            (location.ok(), advertise(instance.as_deref(), listener))
        })
        .await
    }

    /// Like [`serve_with`](Self::serve_with), on any listener: for example a
    /// `tls::TlsListener` (feature `tls`), which serves HTTPS, and HTTP/2 to
    /// clients that negotiate it. The server isn't advertised over mDNS.
    pub async fn serve_with_listener<L>(
        self,
        listener: L,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), ServeError>
    where
        L: Listener,
        L::Addr: Debug,
    {
        self.serve_on(listener, shutdown, |listener| {
            let location = listener.local_addr().map(|addr| format!("{addr:?}"));
            (location.ok(), Advertised::default())
        })
        .await
    }

    /// Serves on `listener`; `describe` gives where, for the log, and the
    /// DNS-SD advertisement to withdraw at the end.
    async fn serve_on<L>(
        self,
        listener: L,
        shutdown: impl Future<Output = ()> + Send + 'static,
        describe: impl FnOnce(&L) -> (Option<String>, Advertised),
    ) -> Result<(), ServeError>
    where
        L: Listener,
        L::Addr: Debug,
    {
        if let Err(failure) = self.runtime.start().await {
            tracing::error!(thing = %failure.thing, "{failure}");
            return Err(failure.into());
        }
        let (location, advertisement) = describe(&listener);
        if let Some(location) = location {
            let things = self.runtime.things().count();
            tracing::info!("serving {things} Things on {location}");
        }

        let stopping = self.shutdown.clone();
        let serve = axum::serve(listener, self.router)
            .with_graceful_shutdown(async move { stopping.cancelled().await });
        let mut server = tokio::spawn(serve.into_future());

        let result = tokio::select! {
            result = &mut server => Some(result),
            () = shutdown => None,
        };
        if let Some(result) = result {
            // The server stopped by itself: an I/O error.
            withdraw(advertisement).await;
            self.runtime.shutdown(self.grace).await;
            return match result {
                Ok(served) => served.map_err(ServeError::Io),
                Err(join) => Err(ServeError::Io(std::io::Error::other(join))),
            };
        }

        tracing::info!("shutting down");
        withdraw(advertisement).await;
        // Stops accepting connections, and tells merged handlers that hold
        // connections open to end them. Closing the broker ends the Things'
        // WebSocket and SSE streams. Otherwise both would keep their
        // connections open for the whole grace period.
        self.shutdown.shut_down();
        self.runtime.broker().close();
        self.runtime.invocations().cancel_all();
        let drained = tokio::time::timeout(self.grace, async {
            let _ = (&mut server).await;
            self.runtime.invocations().wait_idle().await;
        })
        .await;
        if drained.is_err() {
            tracing::warn!(
                "requests or invocations were still running after {:?}",
                self.grace
            );
            server.abort();
        }
        self.runtime.stop().await;
        tracing::info!("stopped");
        Ok(())
    }
}

/// Completes when the process is asked to stop:
///
/// - on Windows: Ctrl-C, Ctrl-Break, the console window closing, log-off or
///   system shutdown;
/// - on Linux and other Unix systems: `SIGINT` (Ctrl-C), `SIGTERM` (`kill`,
///   or systemd stopping a service) or `SIGHUP` (the terminal closing);
/// - elsewhere: Ctrl-C.
///
/// The handlers are installed when the future is first polled. From then on,
/// these signals no longer end the process abruptly: they complete this
/// future instead.
pub async fn shutdown_signal() {
    // Waits for a signal or console event, or forever if its handler
    // couldn't be installed.
    #[cfg(any(windows, unix))]
    macro_rules! event {
        ($install:expr) => {
            async {
                match $install {
                    Ok(mut signal) => {
                        signal.recv().await;
                    }
                    Err(_) => std::future::pending::<()>().await,
                }
            }
        };
    }

    #[cfg(windows)]
    {
        use tokio::signal::windows;

        tokio::select! {
            () = event!(windows::ctrl_c()) => tracing::info!("received Ctrl-C"),
            () = event!(windows::ctrl_break()) => tracing::info!("received Ctrl-Break"),
            () = event!(windows::ctrl_close()) => tracing::info!("the console is closing"),
            () = event!(windows::ctrl_logoff()) => tracing::info!("the user is logging off"),
            () = event!(windows::ctrl_shutdown()) => tracing::info!("the system is shutting down"),
        }
    }
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        tokio::select! {
            () = event!(signal(SignalKind::interrupt())) => tracing::info!("received SIGINT (Ctrl-C)"),
            () = event!(signal(SignalKind::terminate())) => tracing::info!("received SIGTERM"),
            () = event!(signal(SignalKind::hangup())) => tracing::info!("received SIGHUP: the terminal closed"),
        }
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = tokio::signal::ctrl_c().await;
        tracing::info!("received Ctrl-C");
    }
}

/// What `advertise` returns: the advertisement to withdraw at shutdown.
#[cfg(feature = "mdns")]
type Advertised = Option<mdns::Advertisement>;
#[cfg(not(feature = "mdns"))]
type Advertised = ();

/// Starts advertising the server with DNS-SD, if asked to.
/// Failing to advertise is logged; the server serves anyway.
fn advertise(instance: Option<&str>, listener: &TcpListener) -> Advertised {
    let Some(instance) = instance else {
        return Default::default();
    };
    #[cfg(feature = "mdns")]
    {
        let port = listener.local_addr().map(|a| a.port()).unwrap_or_default();
        match mdns::Advertisement::start(instance, port) {
            Ok(advertisement) => {
                tracing::info!(
                    "advertising `{instance}` as {} on port {port}",
                    mdns::DIRECTORY_SERVICE_TYPE
                );
                Some(advertisement)
            }
            Err(error) => {
                tracing::warn!("the server can't be advertised with mDNS: {error}");
                None
            }
        }
    }
    #[cfg(not(feature = "mdns"))]
    {
        let _ = listener;
        tracing::warn!(
            "`{instance}` can't be advertised with mDNS: the server was built without the `mdns` feature"
        );
    }
}

/// Withdraws the advertisement, if there is one.
#[allow(clippy::unused_async)]
async fn withdraw(advertised: Advertised) {
    #[cfg(feature = "mdns")]
    if let Some(advertisement) = advertised {
        let _ = tokio::task::spawn_blocking(move || advertisement.stop()).await;
    }
    #[cfg(not(feature = "mdns"))]
    let () = advertised;
}
