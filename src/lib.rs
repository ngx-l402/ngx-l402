use l402_middleware::caveats::RequestBinding;
use l402_middleware::lndrpc::lnrpc;
use l402_middleware::{bolt12, cln, eclair, l402, lnclient, lnd, lnurl, macaroon_util, nwc, utils};
use log::{debug, error, info, warn};
use ngx::core::Buffer;
use ngx::ffi::{
    nginx_version, ngx_array_push, ngx_chain_t, ngx_command_t, ngx_conf_t, ngx_cycle_s,
    ngx_http_core_run_phases, ngx_http_discard_request_body, ngx_http_finalize_request,
    ngx_http_handler_pt, ngx_http_module_t, ngx_http_phases_NGX_HTTP_ACCESS_PHASE,
    ngx_http_read_client_request_body, ngx_http_request_t, ngx_http_send_special, ngx_int_t,
    ngx_log_s, ngx_module_t, ngx_shared_memory_add, ngx_shm_zone_t, ngx_slab_alloc,
    ngx_slab_pool_t, ngx_str_t, ngx_test_config, ngx_uint_t, NGX_CONF_1MORE, NGX_CONF_NOARGS,
    NGX_CONF_TAKE1, NGX_CONF_TAKE2, NGX_DECLINED, NGX_DONE, NGX_ERROR, NGX_HTTP_COPY,
    NGX_HTTP_DELETE, NGX_HTTP_GET, NGX_HTTP_HEAD, NGX_HTTP_INTERNAL_SERVER_ERROR, NGX_HTTP_LAST,
    NGX_HTTP_LOCK, NGX_HTTP_LOC_CONF, NGX_HTTP_LOC_CONF_OFFSET, NGX_HTTP_MAIN_CONF, NGX_HTTP_MKCOL,
    NGX_HTTP_MODULE, NGX_HTTP_MOVE, NGX_HTTP_NOT_ALLOWED, NGX_HTTP_OPTIONS, NGX_HTTP_PATCH,
    NGX_HTTP_POST, NGX_HTTP_PROPFIND, NGX_HTTP_PROPPATCH, NGX_HTTP_PUT, NGX_HTTP_SPECIAL_RESPONSE,
    NGX_HTTP_SRV_CONF, NGX_HTTP_TRACE, NGX_HTTP_UNLOCK, NGX_LOG_EMERG, NGX_LOG_ERR, NGX_LOG_INFO,
    NGX_LOG_NOTICE, NGX_LOG_WARN, NGX_OK, NGX_RS_MODULE_SIGNATURE,
};
use ngx::http::{
    HTTPStatus, HttpModule, HttpModuleLocationConf, HttpModuleMainConf, HttpModuleServerConf,
    Merge, MergeConfigError, NgxHttpCoreModule, Request,
};
use ngx::{ngx_log_error, ngx_string};
use ngx_l402_core::{McpDecision, McpHeaders, McpSource, McpToolPrice};
use r2d2::{ManageConnection, NopErrorHandler, Pool};
use redis::Client as RedisClient;
use redis::Commands;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::ffi::c_char;
use std::ffi::CStr;
use std::os::raw::c_void;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::runtime::Runtime;

mod cashu;
mod cashu_redemption_logger;
mod manifest;
mod metrics;

static MODULE: OnceLock<L402Module> = OnceLock::new();

/// Cached root key — populated once in the master process during init_module.
/// Workers read from here rather than from the environment, because nginx
/// strips all environment variables from worker processes by default.
static ROOT_KEY_CACHE: OnceLock<Vec<u8>> = OnceLock::new();

/// Read ROOT_KEY from the environment (first call) or from the in-process
/// cache (all subsequent calls, including from worker processes).
///
/// Returns `Err` rather than panicking: this runs under `init_module`, whose
/// caller is nginx's C, so a panic has nothing to unwind into and the runtime
/// aborts. The error travels up to `init_module`, which logs it and returns
/// `-1` for the `[emerg]` nginx expects.
fn require_root_key() -> Result<Vec<u8>, String> {
    if let Some(cached) = ROOT_KEY_CACHE.get() {
        return Ok(cached.clone());
    }

    let key = std::env::var("ROOT_KEY").map_err(|_| {
        "ROOT_KEY environment variable is not set. \
         Generate one with: openssl rand -hex 32"
            .to_string()
    })?;
    if key.len() < 32 {
        return Err(format!(
            "ROOT_KEY must be at least 32 characters long (got {}). \
             Generate one with: openssl rand -hex 32",
            key.len()
        ));
    }

    let bytes = key.into_bytes();
    // A lost race stores the same value, so the loser's copy is still correct.
    let _ = ROOT_KEY_CACHE.set(bytes.clone());
    Ok(bytes)
}

/// Registry of l402-enabled locations, populated at config-parse time and
/// read at `.well-known/l402-services` request time. Each entry holds the
/// location's path and a raw pointer to its `ModuleConfig` — the config
/// lives in nginx's cycle pool, so the pointer remains valid until the
/// next reload, at which point a fresh worker process is started with a
/// new registry.
struct ConfPtr(*const ModuleConfig);
// SAFETY: the ModuleConfig pointers are written once during single-threaded
// config-parse and read-only afterwards. nginx's cycle pool guarantees the
// pointee outlives the registry. There is no aliasing with mutable access.
unsafe impl Send for ConfPtr {}
unsafe impl Sync for ConfPtr {}

struct RouteRegistration {
    path: String,
    conf: ConfPtr,
}

static MANIFEST_REGISTRY: OnceLock<std::sync::Mutex<Vec<RouteRegistration>>> = OnceLock::new();

fn manifest_registry() -> &'static std::sync::Mutex<Vec<RouteRegistration>> {
    MANIFEST_REGISTRY.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

/// Tenants defined by `l402_tenant`, read by `merge` to resolve
/// `l402_tenant_ref`. Only consulted while parsing; locations keep the resolved
/// address, so nothing reads this at request time.
static TENANT_REGISTRY: OnceLock<std::sync::Mutex<ngx_l402_core::TenantRegistry>> = OnceLock::new();

fn tenant_registry() -> &'static std::sync::Mutex<ngx_l402_core::TenantRegistry> {
    TENANT_REGISTRY.get_or_init(Default::default)
}

/// Where each `l402_lnurl_addr` whose Cashu goes to the operator was written,
/// in parse order. `merge` adds each site once, and postconfiguration reports
/// them in one warning instead of one per location.
static CASHU_TO_OPERATOR: OnceLock<std::sync::Mutex<Vec<String>>> = OnceLock::new();

fn cashu_to_operator() -> &'static std::sync::Mutex<Vec<String>> {
    CASHU_TO_OPERATOR.get_or_init(Default::default)
}

/// How to reach Redis, recorded at startup. Pool size is configurable via
/// REDIS_POOL_SIZE (default: cpu_count * 3, min 5, max 50).
static REDIS_URL: OnceLock<String> = OnceLock::new();
static REDIS_POOL_SIZE: OnceLock<u32> = OnceLock::new();
/// This process's pool, opened on first use. Checked out connections are
/// returned automatically on drop.
static REDIS_POOL: OnceLock<Pool<RedisManager>> = OnceLock::new();

/// The longest a worker waits on Redis for one step: a connection, pooled or
/// new, or a reply. Redis answers in well under a millisecond and a lost packet
/// is resent within about 200 ms, so a Redis this slow has stopped answering,
/// and the request gets the answer it would get with Redis down.
const REDIS_TIMEOUT: Duration = Duration::from_millis(500);

/// `redis::Client` with every connection bounded by `REDIS_TIMEOUT`. The
/// client's own manager sets no timeouts, so a Redis that accepts connections
/// but never answers would hold the worker until it did.
struct RedisManager(RedisClient);

impl ManageConnection for RedisManager {
    type Connection = redis::Connection;
    type Error = redis::RedisError;

    fn connect(&self) -> Result<redis::Connection, redis::RedisError> {
        // This timeout covers connecting only; the socket is left without one.
        let conn = self.0.get_connection_with_timeout(REDIS_TIMEOUT)?;
        // A reply that comes after its read timed out is skipped, so the
        // connection stays in step and can go back to the pool.
        conn.set_read_timeout(Some(REDIS_TIMEOUT))?;
        conn.set_write_timeout(Some(REDIS_TIMEOUT))?;
        Ok(conn)
    }

    fn is_valid(&self, conn: &mut redis::Connection) -> Result<(), redis::RedisError> {
        self.0.is_valid(conn)
    }

    fn has_broken(&self, conn: &mut redis::Connection) -> bool {
        self.0.has_broken(conn)
    }
}

/// Redemption interval, set by the master when redemption is on; unset means
/// off. Workers read this instead of the environment, so they cannot reach a
/// different answer and quietly skip the work.
static CASHU_REDEEM_INTERVAL: OnceLock<u64> = OnceLock::new();

/// The Redis pool for this process, opened on first use.
///
/// Never built before nginx forks: r2d2 keeps three background threads for the
/// life of a pool, and a worker inheriting them gets their locks without the
/// threads that release them — it then dies in `parking_lot` on first checkout.
fn redis_pool() -> Option<&'static Pool<RedisManager>> {
    if let Some(pool) = REDIS_POOL.get() {
        return Some(pool);
    }

    let url = REDIS_URL.get()?;
    let size = REDIS_POOL_SIZE.get().copied().unwrap_or(5);
    let client = match RedisClient::open(url.as_str()) {
        Ok(client) => client,
        Err(e) => {
            error!("❌ Failed to create the Redis client: {}", e);
            return None;
        }
    };
    // r2d2's defaults hold a worker on a stalled Redis: it waits 30 s for a
    // connection, and it keeps the whole pool idle and PINGs those one by one
    // at checkout, each PING its own timeout. So wait no longer than for a
    // reply, and keep one connection ready, opening others as needed. r2d2
    // retries a connection that failed to open every half connection_timeout
    // and logs each failure; the request that needed it logs the outage.
    match Pool::builder()
        .max_size(size)
        .min_idle(Some(1))
        .connection_timeout(REDIS_TIMEOUT)
        .error_handler(Box::new(NopErrorHandler))
        .build(RedisManager(client))
    {
        Ok(pool) => {
            // A racing thread may have won; either way `get` returns the winner.
            let _ = REDIS_POOL.set(pool);
            REDIS_POOL.get()
        }
        Err(e) => {
            error!("❌ Failed to build the Redis pool: {}", e);
            None
        }
    }
}

// Cached environment variables — read once at startup, fixed for process lifetime.
// Changing these requires a full restart (SIGHUP will not reload them).
static PREIMAGE_TTL_SECONDS: OnceLock<u64> = OnceLock::new();
static CASHU_TOKEN_TTL_SECONDS: OnceLock<u64> = OnceLock::new();
static PERF_LOG_ENABLED: OnceLock<bool> = OnceLock::new();

/// Single shared tokio runtime for the request handler path.
/// Used by both the 402 challenge generation and Cashu verification code paths.
/// Must be multi-threaded: per-tenant LNURL client creation (get_or_create_lnurl_client)
/// makes HTTPS requests via reqwest which uses spawn_blocking for TLS/DNS operations.
/// A single-threaded runtime has no blocking thread pool, causing those calls to panic.
static HANDLER_RUNTIME: OnceLock<Runtime> = OnceLock::new();

/// This module's load address, resolved at install time.
static MODULE_BASE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Report where a worker died when it takes a fatal signal.
///
/// nginx logs only "worker process N exited on signal 11", which does not say
/// where. This prints the faulting instruction as a module offset, so
/// `addr2line -f -C -e libngx_l402_lib.so <offset>` names the function.
///
/// The handler allocates nothing — a fault inside the allocator leaves its lock
/// held, so allocating here would hang the worker rather than let it die. Hence
/// the hand-rolled number formatting and the base resolved up front.
///
/// Dispositions survive `fork()`, so installing in the master covers every worker.
#[cfg(unix)]
fn install_crash_handler() {
    use std::sync::atomic::Ordering;

    /// Write `value` as hex into `buf` at `pos`, advancing it.
    fn put_hex(buf: &mut [u8; 160], pos: &mut usize, value: usize) {
        const DIGITS: &[u8; 16] = b"0123456789abcdef";
        let mut started = false;
        for shift in (0..16).rev() {
            let nibble = (value >> (shift * 4)) & 0xf;
            if nibble != 0 || started || shift == 0 {
                started = true;
                if *pos < buf.len() {
                    buf[*pos] = DIGITS[nibble];
                    *pos += 1;
                }
            }
        }
    }

    /// Decimal, so the signal number matches what nginx reports.
    fn put_dec(buf: &mut [u8; 160], pos: &mut usize, mut value: usize) {
        let mut digits = [0u8; 20];
        let mut n = 0;
        loop {
            digits[n] = b'0' + (value % 10) as u8;
            n += 1;
            value /= 10;
            if value == 0 {
                break;
            }
        }
        while n > 0 {
            n -= 1;
            if *pos < buf.len() {
                buf[*pos] = digits[n];
                *pos += 1;
            }
        }
    }

    fn put_str(buf: &mut [u8; 160], pos: &mut usize, s: &str) {
        for &b in s.as_bytes() {
            if *pos < buf.len() {
                buf[*pos] = b;
                *pos += 1;
            }
        }
    }

    extern "C" fn on_fatal_signal(
        sig: libc::c_int,
        info: *mut libc::siginfo_t,
        ctx: *mut std::ffi::c_void,
    ) {
        let fault_addr = if info.is_null() {
            0usize
        } else {
            (unsafe { (*info).si_addr() }) as usize
        };

        #[cfg(target_arch = "x86_64")]
        let pc = if ctx.is_null() {
            0usize
        } else {
            unsafe {
                let uc = ctx as *const libc::ucontext_t;
                (*uc).uc_mcontext.gregs[libc::REG_RIP as usize] as usize
            }
        };
        #[cfg(not(target_arch = "x86_64"))]
        let pc = {
            let _ = ctx;
            0usize
        };

        let offset = pc.saturating_sub(MODULE_BASE.load(Ordering::Relaxed));

        let mut buf = [0u8; 160];
        let mut pos = 0usize;
        put_str(&mut buf, &mut pos, "ngx_l402: worker died on signal ");
        put_dec(&mut buf, &mut pos, sig as usize);
        put_str(&mut buf, &mut pos, " at fault addr 0x");
        put_hex(&mut buf, &mut pos, fault_addr);
        put_str(&mut buf, &mut pos, ", module offset 0x");
        put_hex(&mut buf, &mut pos, offset);
        put_str(
            &mut buf,
            &mut pos,
            " (addr2line -f -C -e libngx_l402_lib.so <offset>)\n",
        );
        unsafe { libc::write(2, buf.as_ptr() as *const std::ffi::c_void, pos) };

        // SA_RESETHAND already restored the default disposition; re-raise so the
        // exit status and any core dump are unchanged.
        unsafe { libc::raise(sig) };
    }

    unsafe {
        // dladdr on our own code gives this module's load base.
        let mut dl_info: libc::Dl_info = std::mem::zeroed();
        if libc::dladdr(
            install_crash_handler as *const std::ffi::c_void,
            &mut dl_info,
        ) != 0
        {
            MODULE_BASE.store(dl_info.dli_fbase as usize, Ordering::Relaxed);
        }

        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_fatal_signal as *const () as libc::sighandler_t;
        sa.sa_flags = libc::SA_SIGINFO | libc::SA_RESETHAND;
        libc::sigemptyset(&mut sa.sa_mask);
        for sig in [libc::SIGSEGV, libc::SIGBUS, libc::SIGILL, libc::SIGABRT] {
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
}

#[cfg(not(unix))]
fn install_crash_handler() {}

fn get_handler_runtime() -> &'static Runtime {
    HANDLER_RUNTIME.get_or_init(|| {
        match tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("FATAL: failed to create tokio runtime: {}", e);
                std::process::abort();
            }
        }
    })
}

fn perf_log_enabled() -> bool {
    *PERF_LOG_ENABLED.get_or_init(|| {
        std::env::var("L402_PERF_LOG")
            .map(|v| v.trim().to_lowercase() == "true")
            .unwrap_or(false)
    })
}

fn get_preimage_ttl() -> u64 {
    *PREIMAGE_TTL_SECONDS.get_or_init(|| {
        std::env::var("L402_PREIMAGE_TTL_SECONDS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(86400)
    })
}

fn get_cashu_token_ttl() -> u64 {
    *CASHU_TOKEN_TTL_SECONDS.get_or_init(|| {
        std::env::var("L402_CASHU_TOKEN_TTL_SECONDS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(86400)
    })
}

// Cache for LNURL clients - lazy initialization on first use per address
// Uses RwLock instead of Mutex since reads (cache hits) vastly outnumber writes (new client creation)
// The nested type mirrors the cached value's shape; extracting a `type`
// alias for it is intentionally deferred.
#[allow(clippy::type_complexity)]
static LNURL_CLIENT_CACHE: OnceLock<
    tokio::sync::RwLock<HashMap<String, Arc<tokio::sync::Mutex<dyn lnclient::LNClient + Send>>>>,
> = OnceLock::new();

/// Configured LN backend type (`LNURL`, `LND`, `NWC`, ...) captured once at
/// init for use in structured dry-run log lines.
static LN_BACKEND_LABEL: OnceLock<String> = OnceLock::new();

/// LNClientConfig saved by the master process so each worker can re-create its
/// own LN client connection within the worker's own tokio runtime.
static LN_CLIENT_CONFIG: OnceLock<lnclient::LNClientConfig> = OnceLock::new();

/// Per-worker LN client, lazily initialized on the first request in each nginx
/// worker process within HANDLER_RUNTIME. A tonic Channel established in the
/// master process loses its epoll registrations after fork(), causing
/// "Service was not ready: transport error" on the first RPC. Creating the
/// client inside the worker avoids this.
static WORKER_LN_CLIENT: tokio::sync::OnceCell<Arc<tokio::sync::Mutex<dyn lnclient::LNClient>>> =
    tokio::sync::OnceCell::const_new();

/// Get or create a cached LNURL client for the given address
/// This function is also used by cashu.rs for multi-tenant redemption
pub async fn get_or_create_lnurl_client(
    addr: &str,
) -> Result<Arc<tokio::sync::Mutex<dyn lnclient::LNClient + Send>>, String> {
    let cache = LNURL_CLIENT_CACHE.get_or_init(|| tokio::sync::RwLock::new(HashMap::new()));

    // Fast path: read lock for cache hit (no write contention)
    {
        let cache_guard = cache.read().await;
        if let Some(client) = cache_guard.get(addr) {
            debug!("Using cached LNURL client for: {}", addr);
            return Ok(client.clone());
        }
    }

    // Create a new client
    info!("Creating new LNURL client for: {}", addr);
    let ln_client_config = lnclient::LNClientConfig {
        ln_client_type: "LNURL".to_string(),
        lnd_config: None,
        lnurl_config: Some(lnurl::LNURLOptions {
            address: addr.to_string(),
        }),
        nwc_config: None,
        cln_config: None,
        bolt12_config: None,
        eclair_config: None,
        root_key: require_root_key()?,
    };

    match lnurl::LnAddressUrlResJson::new_client(&ln_client_config).await {
        Ok(ln_client) => {
            let client_arc = ln_client;
            // Re-check under write lock to avoid duplicate creation from concurrent requests
            let mut cache_guard = cache.write().await;
            if let Some(existing) = cache_guard.get(addr) {
                return Ok(existing.clone());
            }
            cache_guard.insert(addr.to_string(), client_arc.clone());
            info!("✅ Cached LNURL client for: {}", addr);
            Ok(client_arc)
        }
        Err(e) => {
            error!("❌ Failed to create LNURL client for {}: {}", addr, e);
            Err(format!("Failed to create LNURL client: {}", e))
        }
    }
}

/// Fast-fail pre-check: returns true if the preimage is already known-used.
/// This is NOT the authoritative admission gate — it only avoids wasted CPU
/// on obvious replays. The atomic SET NX in store_preimage_as_used() is
/// the true gate and closes the TOCTOU window between concurrent workers.
/// Fails open (returns false) if Redis is unavailable.
fn is_preimage_used(preimage: &[u8]) -> bool {
    let redis_key = preimage_redis_key(preimage);
    let Some(pool) = redis_pool() else {
        return PREIMAGE_CACHE.with(|c| c.borrow().contains(&redis_key));
    };
    let mut conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return false,
    };
    conn.exists::<_, bool>(&redis_key).unwrap_or(false)
}

// Per-worker replay cache, used when Redis is not configured. Redis is the
// authoritative cross-worker gate; this is the single-worker fallback the docs
// promise operators who run without it. Mirrors the Cashu path's
// PROCESSED_TOKENS, and holds the hashed key rather than the raw preimage so no
// payment secret outlives the request.
thread_local! {
    static PREIMAGE_CACHE: std::cell::RefCell<ngx_l402_core::ReplayCache> =
        std::cell::RefCell::new(ngx_l402_core::ReplayCache::default());
}

/// Warn once per worker that replay protection is degraded, rather than on
/// every request.
static NO_REDIS_REPLAY_REPORTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn warn_replay_is_in_process_only() {
    if !NO_REDIS_REPLAY_REPORTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        warn!(
            "⚠️ Redis not configured — preimage replay protection is per-worker, bounded to \
             {} entries, and lost on reload. Multi-worker deployments require Redis.",
            ngx_l402_core::DEFAULT_REPLAY_CACHE_CAP
        );
    }
}

/// Why an atomic replay-claim (`store_*_as_used`) did not produce a definitive
/// stored / already-stored result.
///
/// A *typed* distinction — rather than matching on an error-message substring —
/// keeps the "Redis intentionally absent" vs "Redis down" decision robust
/// against message rewording, and lets every caller apply a consistent
/// fail-open (unconfigured) vs fail-closed (outage) policy.
pub enum ReplayClaimError {
    /// `REDIS_POOL` is not set — Redis was never configured. Callers may fall
    /// back to in-process (single-worker) replay protection.
    NotConfigured,
    /// Redis is configured but the pool/connection/command failed. Callers
    /// should fail closed to prevent replay during the outage.
    Unavailable(String),
}

impl std::fmt::Display for ReplayClaimError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReplayClaimError::NotConfigured => write!(f, "Redis not configured"),
            ReplayClaimError::Unavailable(e) => write!(f, "Redis unavailable: {}", e),
        }
    }
}

/// Why `redis_pool()` returned `None`. It collapses two cases a replay path must
/// not treat alike: `REDIS_URL` was never set, or it was set and the pool could
/// not be built. The second is an outage — r2d2's `build()` calls
/// `wait_for_initialization()`, so it returns `Ok` only once a connection is
/// actually established — and anyone who can take Redis down can induce it.
/// Falling back to per-worker protection there would unlock replay on demand.
///
/// A *malformed* `REDIS_URL` also lands on `NotConfigured`: `RedisClient::open`
/// only parses, so it fails at boot with an error log and the module never has
/// Redis at all. That is a startup mistake to fix, not an attacker-inducible
/// transition out of a working state.
fn redis_absence_reason() -> ReplayClaimError {
    if REDIS_URL.get().is_some() {
        ReplayClaimError::Unavailable("configured, but the pool could not be built".to_string())
    } else {
        ReplayClaimError::NotConfigured
    }
}

/// Map an atomic preimage replay-claim to the nginx access-phase return code.
/// Centralizes the configured-vs-unreachable Redis policy so the auto-detect and
/// classic verification paths stay consistent:
///   - claimed (first use)       -> admit (NGX_DECLINED)
///   - already claimed           -> reject as replay (401)
///   - Redis configured but down -> fail closed (503) to prevent replay
///
/// `store_preimage_as_used` resolves an unconfigured Redis itself, against the
/// per-worker cache, so `NotConfigured` does not reach here from that path. The
/// arm remains for other callers of the shared [`ReplayClaimError`].
fn handle_preimage_claim(result: Result<bool, ReplayClaimError>) -> isize {
    match result {
        Ok(true) => NGX_DECLINED as isize,
        Ok(false) => {
            warn!("🚨 Preimage already claimed — replay rejected");
            401
        }
        Err(ReplayClaimError::NotConfigured) => {
            warn_replay_is_in_process_only();
            NGX_DECLINED as isize
        }
        Err(ReplayClaimError::Unavailable(e)) => {
            error!(
                "❌ Redis unavailable for preimage claim — rejecting to prevent replay: {}",
                e
            );
            503
        }
    }
}

/// Atomically store a preimage as used via SET NX (single round-trip).
/// Returns Ok(true) if stored successfully (first use), Ok(false) if already existed (race with another worker).
/// Called ONLY after successful verification to avoid burning preimages on transient failures.
///
/// `macaroon_timeout` is the lifetime, in seconds, of the macaroon this preimage
/// was paired with (`0` = never expires). The marker MUST outlive the macaroon:
/// if it expires first, the same `L402 <macaroon>:<preimage>` pair passes
/// `SET NX` again and the payment is replayable once per TTL window forever.
/// So the marker is persisted with no expiry when the macaroon never expires,
/// and otherwise held for at least the macaroon's own lifetime.
fn store_preimage_as_used(
    preimage: &[u8],
    macaroon_timeout: i64,
) -> Result<bool, ReplayClaimError> {
    let redis_key = preimage_redis_key(preimage);

    // No Redis is an operator's deliberate choice: degrade to per-worker
    // protection, as the Cashu path does. A *configured* Redis that cannot be
    // reached fails closed instead — that case is attacker-inducible and must
    // not unlock replay.
    let Some(pool) = redis_pool() else {
        return match redis_absence_reason() {
            ReplayClaimError::NotConfigured => {
                warn_replay_is_in_process_only();
                Ok(PREIMAGE_CACHE.with(|c| c.borrow_mut().claim(&redis_key)))
            }
            e => Err(e),
        };
    };

    let mut conn = pool
        .get()
        .map_err(|e| ReplayClaimError::Unavailable(format!("connection: {}", e)))?;

    // `None` = store without EX. Never-expiring macaroons need never-expiring
    // markers; the alternative is a guaranteed replay window once the TTL lapses.
    let ttl = if macaroon_timeout > 0 {
        Some(get_preimage_ttl().max(macaroon_timeout as u64))
    } else {
        None
    };

    // SET NX [EX ttl] — atomic store-if-absent
    let mut cmd = redis::cmd("SET");
    cmd.arg(&redis_key).arg("used").arg("NX");
    if let Some(ttl) = ttl {
        cmd.arg("EX").arg(ttl);
    }

    match cmd.query::<Option<String>>(&mut *conn) {
        Ok(Some(_)) => {
            match ttl {
                Some(ttl) => info!("✅ Preimage stored as used (TTL: {}s)", ttl),
                None => info!("✅ Preimage stored as used (no expiry — macaroon never expires)"),
            }
            Ok(true)
        }
        Ok(None) => {
            // Another worker stored it between our EXISTS check and this SET NX — that's fine
            Ok(false)
        }
        Err(e) => Err(ReplayClaimError::Unavailable(format!("SET NX: {}", e))),
    }
}

/// Helper: compute the Redis key for a preimage (single SHA256 hash, reusable).
fn preimage_redis_key(preimage: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(preimage);
    format!("l402:preimage:{}", hex::encode(hasher.finalize()))
}

/// Check if a Cashu token has been used before (replay attack prevention).
/// Returns true if token is already used, false if it's new.
/// Fails open (returns false) if Redis is unavailable.
pub fn is_cashu_token_used(token: &str) -> bool {
    let Some(pool) = redis_pool() else {
        warn!("⚠️ Redis not configured - Cashu token replay protection limited to memory");
        return false;
    };

    let mut conn = match pool.get() {
        Ok(c) => c,
        Err(e) => {
            error!(
                "❌ Failed to get Redis connection for Cashu token check: {}",
                e
            );
            return false; // fail-open
        }
    };

    let redis_key = cashu_token_redis_key(token);

    match conn.exists::<_, bool>(&redis_key) {
        Ok(exists) => {
            if exists {
                warn!("⚠️ Cashu token replay attack detected");
            }
            exists
        }
        Err(e) => {
            error!("❌ Failed to check Cashu token in Redis: {}", e);
            false // fail-open
        }
    }
}

/// Atomically store a Cashu token as used via SET NX EX (single round-trip).
/// Called ONLY after successful verification to avoid burning tokens on transient failures.
pub fn store_cashu_token_as_used(token: &str) -> Result<bool, ReplayClaimError> {
    let Some(pool) = redis_pool() else {
        return Err(redis_absence_reason());
    };

    let mut conn = pool
        .get()
        .map_err(|e| ReplayClaimError::Unavailable(format!("connection: {}", e)))?;

    let redis_key = cashu_token_redis_key(token);
    let ttl = get_cashu_token_ttl();

    match redis::cmd("SET")
        .arg(&redis_key)
        .arg("used")
        .arg("NX")
        .arg("EX")
        .arg(ttl)
        .query::<Option<String>>(&mut *conn)
    {
        Ok(Some(_)) => {
            info!("✅ Cashu token stored as used (TTL: {}s)", ttl);
            Ok(true)
        }
        Ok(None) => Ok(false),
        Err(e) => Err(ReplayClaimError::Unavailable(format!("SET NX: {}", e))),
    }
}

/// Release a Cashu replay claim previously taken by `store_cashu_token_as_used`.
///
/// Used to compensate when a step *after* the atomic claim fails (e.g. the
/// database write): without this, the Redis key would stay set and a legitimate
/// retry would be rejected until the TTL expired even though the proofs were
/// never persisted. Best-effort — failures are logged, not propagated.
pub fn release_cashu_token(token: &str) {
    let Some(pool) = redis_pool() else {
        return;
    };
    let mut conn = match pool.get() {
        Ok(c) => c,
        Err(e) => {
            warn!(
                "⚠️ Could not release Cashu replay claim (no Redis conn): {}",
                e
            );
            return;
        }
    };
    let redis_key = cashu_token_redis_key(token);
    if let Err(e) = redis::cmd("DEL").arg(&redis_key).query::<i64>(&mut *conn) {
        warn!(
            "⚠️ Failed to release Cashu replay claim {}: {}",
            redis_key, e
        );
    }
}

/// Helper: compute the Redis key for a Cashu token.
fn cashu_token_redis_key(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    format!("l402:cashu_token:{}", hex::encode(hasher.finalize()))
}

/// Look up a previously-cached preimage for a settled invoice.
/// Key: `l402:settled:<payment_hash_hex>` → `<preimage_hex>`
pub fn get_cached_settled_preimage(payment_hash: &[u8]) -> Option<Vec<u8>> {
    let pool = redis_pool()?;
    let mut conn = pool.get().ok()?;
    let hash_hex = hex::encode(payment_hash);
    let redis_key = format!("l402:settled:{}", hash_hex);
    let stored: Option<String> = conn.get(&redis_key).unwrap_or(None);
    stored.and_then(|h| hex::decode(h).ok())
}

/// Cache a preimage for a settled invoice with TTL (same as preimage TTL).
pub fn cache_settled_preimage(payment_hash: &[u8], preimage: &[u8]) -> Result<(), String> {
    let pool = redis_pool().ok_or("Redis not configured")?;
    let mut conn = pool
        .get()
        .map_err(|e| format!("Failed to get Redis connection: {}", e))?;

    let hash_hex = hex::encode(payment_hash);
    let preimage_hex = hex::encode(preimage);
    let redis_key = format!("l402:settled:{}", hash_hex);

    conn.set_ex::<_, _, ()>(&redis_key, preimage_hex, get_preimage_ttl())
        .map_err(|e| format!("Failed to cache settled preimage: {}", e))?;

    info!(
        "✅ Cached settled preimage for payment_hash {}",
        &hash_hex[..16]
    );
    Ok(())
}

/// Notes for 2 seconds that the node called an invoice unpaid. A token is free
/// until it is paid, and its holder can send it as often as they like. The
/// payment page asks every 3 seconds.
fn unpaid_key(payment_hash: &[u8]) -> String {
    format!("l402:unpaid:{}", hex::encode(payment_hash))
}

fn is_known_unpaid(payment_hash: &[u8]) -> bool {
    redis_pool()
        .and_then(|pool| pool.get().ok())
        .is_some_and(|mut conn| conn.exists(unpaid_key(payment_hash)).unwrap_or(false))
}

/// Parse the macaroon from an L402 authorization string and return
/// the raw 32-byte payment hash embedded in its identifier.
///
/// Accepts both formats:
///   - `L402 <macaroon_b64>:<preimage_hex>`  (classic)
///   - `L402 <macaroon_b64>`                 (auto-detect)
pub fn extract_payment_hash_from_auth_str(auth_str: &str) -> Result<Vec<u8>, String> {
    let token = auth_str
        .trim()
        .trim_start_matches("L402 ")
        .trim_start_matches("Bearer ");

    // Take only the macaroon part (before any ':')
    let macaroon_b64 = token.split(':').next().unwrap_or(token);

    let mac = utils::get_macaroon_from_string(macaroon_b64.to_string())
        .map_err(|e| format!("Failed to deserialize macaroon: {}", e))?;

    // The identifier holds the raw payment-hash bytes (usually 32 bytes).
    // We extract the raw hash here for the node lookup by stripping the leading
    // 0xff sentinel if the identifier length is 33 bytes.
    let id_bytes = mac.identifier().0.clone();

    let hash_bytes: Vec<u8> = if id_bytes.len() == 33 && id_bytes[0] == 0xff {
        // Drop the 0xff version byte to get the 32-byte hash
        id_bytes[1..].to_vec()
    } else if id_bytes.len() == 32 {
        id_bytes.clone()
    } else {
        // Fallback for unexpected lengths: skip leading 0xff until we find 32 bytes
        let stripped: Vec<u8> = id_bytes
            .iter()
            .copied()
            .skip_while(|&b| b == 0xff)
            .collect();

        if stripped.len() == 32 {
            stripped
        } else {
            return Err(format!(
                "Unexpected identifier length: {} bytes (expected 32 after stripping 0xff)",
                stripped.len()
            ));
        }
    };

    Ok(hash_bytes)
}

pub struct L402Module {
    root_key: Vec<u8>,
}

impl L402Module {
    pub async fn new() -> Result<Self, String> {
        info!("🚀 Creating new L402Module");

        // Record how to reach Redis; do not build the pool here.
        //
        // r2d2 keeps three background threads for the life of a pool, and this
        // runs in the master before nginx forks. Workers would inherit those
        // threads' locks without the threads, then die in parking_lot on their
        // first checkout. The master never reads Redis anyway — each worker
        // builds its own pool on first use, in `redis_pool`.
        if let Ok(redis_url) = std::env::var("REDIS_URL") {
            // Pool size: configurable via REDIS_POOL_SIZE.
            // Default heuristic: nginx workers are CPU-bound, Redis ops are fast,
            // so 3 connections per logical CPU is plenty. Clamped to [5, 50].
            let cpu_count = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4); // Fall back to 4 if detection fails
            let default_pool_size = (cpu_count * 3).clamp(5, 50) as u32;
            let pool_size = std::env::var("REDIS_POOL_SIZE")
                .ok()
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(default_pool_size);

            // Validate the URL now, so a typo is a startup error rather than a
            // surprise on the first request in every worker.
            match RedisClient::open(redis_url.clone()) {
                Ok(_) => {
                    let _ = REDIS_URL.set(redis_url.clone());
                    let _ = REDIS_POOL_SIZE.set(pool_size);
                    info!(
                        "✅ Redis configured (max_size={}) at {} — pool opens per worker",
                        pool_size,
                        ngx_l402_core::redact_redis_url(&redis_url)
                    );
                }
                Err(e) => error!("❌ Failed to create Redis client: {}", e),
            }
        } else {
            info!("ℹ️ No REDIS_URL configured — Redis features disabled");
        }

        // Get environment variables
        let ln_client_type =
            std::env::var("LN_CLIENT_TYPE").unwrap_or_else(|_| "LNURL".to_string());
        info!("⚡ Using LN client type: {}", ln_client_type);

        let ln_client_config = match ln_client_type.as_str() {
            "LNURL" => {
                info!("🔧 Configuring LNURL client");
                let address =
                    std::env::var("LNURL_ADDRESS").unwrap_or_else(|_| "lnurl_address".to_string());
                info!("🔗 Using LNURL address: {}", address);
                lnclient::LNClientConfig {
                    ln_client_type,
                    lnd_config: None,
                    lnurl_config: Some(lnurl::LNURLOptions { address }),
                    nwc_config: None,
                    cln_config: None,
                    bolt12_config: None,
                    eclair_config: None,
                    root_key: require_root_key()?,
                }
            }
            "LND" => {
                info!("🔧 Configuring LND client");

                // Check if using LNC (Lightning Node Connect)
                let lnc_pairing_phrase = std::env::var("LNC_PAIRING_PHRASE").ok();
                let lnc_mailbox_server = std::env::var("LNC_MAILBOX_SERVER").ok();

                // Configure based on connection type
                let lnd_options = if lnc_pairing_phrase.is_some() {
                    // LNC mode - only pairing phrase needed, no cert/macaroon required
                    info!("🔗 Using LNC (Lightning Node Connect) mode");
                    if let Some(ref phrase) = lnc_pairing_phrase {
                        info!(
                            "📱 LNC pairing phrase configured (length: {})",
                            phrase.len()
                        );
                    }
                    if let Some(ref server) = lnc_mailbox_server {
                        info!("📮 LNC mailbox server: {}", server);
                    }
                    lnd::LNDOptions {
                        address: None,
                        macaroon_file: None,
                        cert_file: None,
                        socks5_proxy: None,
                        lnc_pairing_phrase,
                        lnc_mailbox_server,
                    }
                } else {
                    // Traditional LND mode - all required
                    info!("⚡ Using traditional LND mode");
                    let address = std::env::var("LND_ADDRESS")
                        .unwrap_or_else(|_| "localhost:10009".to_string());
                    info!("🔗 Using LND address: {}", address);
                    let socks5_proxy = std::env::var("SOCKS5_PROXY").ok();
                    if let Some(ref proxy) = socks5_proxy {
                        info!("🔒 Using SOCKS5 proxy: {}", proxy);
                    }
                    lnd::LNDOptions {
                        address: Some(address),
                        macaroon_file: Some(
                            std::env::var("MACAROON_FILE_PATH")
                                .unwrap_or_else(|_| "admin.macaroon".to_string()),
                        ),
                        cert_file: Some(
                            std::env::var("CERT_FILE_PATH")
                                .unwrap_or_else(|_| "tls.cert".to_string()),
                        ),
                        socks5_proxy,
                        lnc_pairing_phrase: None,
                        lnc_mailbox_server: None,
                    }
                };

                lnclient::LNClientConfig {
                    ln_client_type,
                    lnd_config: Some(lnd_options),
                    lnurl_config: None,
                    nwc_config: None,
                    cln_config: None,
                    bolt12_config: None,
                    eclair_config: None,
                    root_key: require_root_key()?,
                }
            }
            "NWC" => {
                info!("🔧 Configuring NWC client");
                let uri = std::env::var("NWC_URI").unwrap_or_else(|_| "nwc_uri".to_string());
                // NOTE: never log the full NWC URI — it contains `secret=<hex>`,
                // the wallet connection secret. Log only the scheme/relay shape.
                info!("🔗 NWC client configured (URI redacted)");
                lnclient::LNClientConfig {
                    ln_client_type,
                    lnd_config: None,
                    lnurl_config: None,
                    cln_config: None,
                    nwc_config: Some(nwc::NWCOptions { uri }),
                    bolt12_config: None,
                    eclair_config: None,
                    root_key: require_root_key()?,
                }
            }
            "CLN" => {
                info!("🔧 Configuring CLN client");
                let lightning_dir = std::env::var("CLN_LIGHTNING_RPC_FILE_PATH")
                    .unwrap_or_else(|_| "CLN_LIGHTNING_RPC_FILE_PATH".to_string());
                info!("🖾 Using CLN LIGHTNING RPC FILE PATH: {}", lightning_dir);
                lnclient::LNClientConfig {
                    ln_client_type,
                    lnd_config: None,
                    lnurl_config: None,
                    nwc_config: None,
                    cln_config: Some(cln::CLNOptions { lightning_dir }),
                    bolt12_config: None,
                    eclair_config: None,
                    root_key: require_root_key()?,
                }
            }
            "BOLT12" => {
                info!("🔧 Configuring BOLT12 client");
                let offer =
                    std::env::var("BOLT12_OFFER").unwrap_or_else(|_| "bolt12_offer".to_string());
                let lightning_dir = std::env::var("CLN_LIGHTNING_RPC_FILE_PATH")
                    .unwrap_or_else(|_| "CLN_LIGHTNING_RPC_FILE_PATH".to_string());
                info!("⚡ Using BOLT12 Offer: {}", offer);
                info!(
                    "🖾 Using CLN LIGHTNING RPC FILE PATH for BOLT12: {}",
                    lightning_dir
                );
                lnclient::LNClientConfig {
                    ln_client_type,
                    lnd_config: None,
                    lnurl_config: None,
                    nwc_config: None,
                    // CLN is still required to fetch invoices from the reusable offer.
                    cln_config: Some(cln::CLNOptions {
                        lightning_dir: lightning_dir.clone(),
                    }),
                    bolt12_config: Some(bolt12::Bolt12Options {
                        offer,
                        lightning_dir,
                    }),
                    eclair_config: None,
                    root_key: require_root_key()?,
                }
            }
            "ECLAIR" => {
                info!("🔧 Configuring ECLAIR client");
                let address = std::env::var("ECLAIR_ADDRESS")
                    .unwrap_or_else(|_| "http://localhost:8080".to_string());
                // No hardcoded fallback: a default credential is a security
                // hole. If ECLAIR_PASSWORD is unset we use an empty password so
                // the connection fails to authenticate loudly rather than
                // silently trying a well-known default.
                let password = std::env::var("ECLAIR_PASSWORD").unwrap_or_else(|_| {
                    error!("❌ ECLAIR_PASSWORD is not set — Eclair requests will fail to authenticate. There is no default credential.");
                    String::new()
                });
                info!("🔗 Using ECLAIR address: {}", address);
                lnclient::LNClientConfig {
                    ln_client_type,
                    lnd_config: None,
                    lnurl_config: None,
                    nwc_config: None,
                    cln_config: None,
                    bolt12_config: None,
                    eclair_config: Some(eclair::EclairOptions {
                        api_url: address,
                        password,
                    }),
                    root_key: require_root_key()?,
                }
            }
            _ => {
                // Fail at startup, not per request: an unknown type would
                // otherwise boot and 500 every protected request on lazy init.
                return Err(format!(
                    "unknown LN_CLIENT_TYPE '{}'; expected LND, LNURL, NWC, CLN, BOLT12, or ECLAIR",
                    ln_client_type
                ));
            }
        };

        let root_key = ln_client_config.root_key.clone();

        let _ = LN_CLIENT_CONFIG.set(ln_client_config);
        Ok(Self { root_key })
    }

    /// Auto-detect settlement: ask the worker's LN client whether the invoice
    /// for `payment_hash` is settled and, if so, return its preimage. Uses the
    /// same per-worker client (and runtime) as invoice generation, so there is
    /// no cross-runtime tonic channel. LNURL and LND over the LNC mailbox can't
    /// answer and return an error.
    pub async fn lookup_invoice(&self, payment_hash: Vec<u8>) -> Result<Option<Vec<u8>>, String> {
        let ln_client = match WORKER_LN_CLIENT
            .get_or_try_init(|| async {
                let config = LN_CLIENT_CONFIG.get().ok_or_else(
                    || -> Box<dyn std::error::Error + Send + Sync> {
                        "LN client config not available in worker".into()
                    },
                )?;
                lnclient::LNClientConn::init(config).await
            })
            .await
        {
            Ok(c) => Arc::clone(c),
            Err(e) => return Err(format!("worker LN client init failed: {}", e)),
        };

        let guard = ln_client.lock().await;
        // Another request may have asked while this one waited.
        if is_known_unpaid(&payment_hash) {
            return Ok(None);
        }
        let unpaid_key = unpaid_key(&payment_hash);
        let preimage = guard
            .lookup_invoice(payment_hash)
            .await
            .map_err(|e| e.to_string())?;
        if preimage.is_none() {
            let conn = redis_pool().and_then(|pool| pool.get().ok());
            let _ = conn.map(|mut conn| conn.set_ex::<_, _, ()>(unpaid_key, 1, 2));
        }
        Ok(preimage)
    }

    pub async fn get_l402_header(
        &self,
        mut caveats: Vec<String>,
        amount_msat: i64,
        timeout_secs: i64,
        lnurl_addr: Option<String>,
    ) -> Option<String> {
        let ln_invoice = lnrpc::Invoice {
            value_msat: amount_msat,
            memo: l402::L402_HEADER.to_string(),
            ..Default::default()
        };

        debug!("Invoice value: {} msat", amount_msat);

        let (invoice, payment_hash) = if let Some(ref addr) = lnurl_addr {
            debug!("Using per-location LNURL address for invoice: {}", addr);

            match get_or_create_lnurl_client(addr).await {
                Ok(ln_client) => {
                    let ln_client_conn = lnclient::LNClientConn { ln_client };
                    match ln_client_conn.generate_invoice(ln_invoice).await {
                        Ok(result) => result,
                        Err(e) => {
                            error!("❌ Error generating invoice via LNURL {}: {}", addr, e);
                            return None;
                        }
                    }
                }
                Err(e) => {
                    error!("❌ Error getting LNURL client for {}: {}", addr, e);
                    return None;
                }
            }
        } else {
            // Use a per-worker client lazily created within HANDLER_RUNTIME:
            // a client created in the nginx master process loses its tonic
            // Channel epoll registrations across fork(), failing the first RPC.
            let ln_client = match WORKER_LN_CLIENT
                .get_or_try_init(|| async {
                    let config = LN_CLIENT_CONFIG.get().ok_or_else(
                        || -> Box<dyn std::error::Error + Send + Sync> {
                            "LN client config not available in worker".into()
                        },
                    )?;
                    lnclient::LNClientConn::init(config).await
                })
                .await
            {
                Ok(c) => Arc::clone(c),
                Err(e) => {
                    error!("❌ Error initializing worker LN client: {}", e);
                    return None;
                }
            };
            let ln_client_conn = lnclient::LNClientConn { ln_client };
            match ln_client_conn.generate_invoice(ln_invoice).await {
                Ok(result) => result,
                Err(e) => {
                    error!("❌ Error generating invoice: {}", e);
                    return None;
                }
            }
        };

        debug!("📜 Generated invoice: {}", invoice);

        // Only add expiry time caveat if timeout_secs > 0
        if timeout_secs > 0 {
            let expiry = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64
                + timeout_secs;
            caveats.push(format!("ExpiresAt = {}", expiry));
        }

        match macaroon_util::get_macaroon_as_string(payment_hash, caveats, self.root_key.clone()) {
            Ok(macaroon_string) => {
                let header_value = l402::format_challenge(&macaroon_string, &invoice);
                debug!("🍪 Generated macaroon header: {}", header_value);
                Some(header_value)
            }
            Err(error) => {
                error!("❌ Error generating macaroon: {}", error);
                None
            }
        }
    }

    pub async fn verify_cashu_token(
        &self,
        token: &str,
        amount_msat: i64,
        lnurl_addr: Option<String>,
    ) -> Result<(), cashu::CashuError> {
        // Check if P2PK mode is enabled (use initialized state, not env vars)
        if cashu::is_p2pk_mode_enabled() {
            info!("🔐 Using P2PK local verification mode");
            cashu::verify_cashu_token_p2pk(token, amount_msat, lnurl_addr).await
        } else {
            info!("💰 Using standard Cashu verification (with mint receive)");
            cashu::verify_cashu_token(token, amount_msat, lnurl_addr).await
        }
    }

    pub fn get_cashu_payment_request(&self, amount_msat: i64) -> Option<String> {
        // Not gated on P2PK: a standard-mode gateway accepts NUT-24 tokens, and
        // without this challenge a wallet has no way to learn the amount, unit
        // or accepted mints. cashu.me fails outright on a 402 with no X-Cashu.
        if !cashu::is_cashu_ecash_enabled() {
            return None;
        }

        // NUT-24's `m` names the mints a token may come from. With no whitelist
        // there is nothing to advertise, and the request would send the client
        // to any mint at all — which verification then rejects.
        if let Some(whitelisted_mints) = cashu::get_whitelisted_mints() {
            match cashu::generate_payment_request(amount_msat, whitelisted_mints) {
                Ok(req) => {
                    info!(
                        "✅ Generated X-Cashu payment request: {}",
                        &req[..50.min(req.len())]
                    );
                    Some(req)
                }
                Err(e) => {
                    error!("❌ Failed to generate payment request: {}", e);
                    None
                }
            }
        } else {
            error!("❌ No whitelisted mints configured; cannot advertise a Cashu challenge");
            None
        }
    }

    /// Fetch per-path price (`<path>` key) and LNURL override (`lnurl:<path>` key)
    /// in a single Redis pipeline. Two GETs become one round-trip.
    /// Returns `(0, None)` if Redis is unavailable or the keys are missing.
    /// Redis price and LNURL for `path`, plus the price under `tool_key` when
    /// the request is an MCP tool call. Prices are 0 when unset.
    pub fn get_dynamic_config(
        &self,
        path: &str,
        tool_key: Option<&str>,
    ) -> (i64, Option<String>, i64) {
        let Some(pool) = redis_pool() else {
            return (0, None, 0);
        };
        let Ok(mut conn) = pool.get() else {
            return (0, None, 0);
        };
        let lnurl_key = format!("lnurl:{}", path);
        let mut pipe = redis::pipe();
        pipe.get(path).get(&lnurl_key);
        let Some(tool_key) = tool_key else {
            return match pipe.query::<(Option<i64>, Option<String>)>(&mut *conn) {
                Ok((price, lnurl)) => (price.unwrap_or(0), lnurl, 0),
                Err(_) => (0, None, 0),
            };
        };
        match pipe
            .get(tool_key)
            .query::<(Option<i64>, Option<String>, Option<i64>)>(&mut *conn)
        {
            Ok((price, lnurl, tool_price)) => (price.unwrap_or(0), lnurl, tool_price.unwrap_or(0)),
            Err(_) => (0, None, 0),
        }
    }
}

impl HttpModule for L402Module {
    fn module() -> &'static ngx_module_t {
        unsafe { &*::core::ptr::addr_of!(ngx_http_l402_module) }
    }

    unsafe extern "C" fn preconfiguration(_cf: *mut ngx_conf_t) -> ngx_int_t {
        // Clear the manifest registry at the start of each config parse.
        // On `nginx -s reload`, the master parses the new config; without
        // this clear we'd accumulate stale (path, conf_ptr) entries from
        // the previous cycle whose pool memory has been freed — reading
        // them later from /.well-known/l402-services is a use-after-free.
        if let Ok(mut reg) = manifest_registry().lock() {
            reg.clear();
        }
        // A reload re-parses every `l402_tenant`; keeping the old set would
        // turn each one into a duplicate and let removed tenants still resolve.
        if let Ok(mut reg) = tenant_registry().lock() {
            reg.clear();
        }
        // A parse that failed before postconfiguration leaves its sites behind.
        if let Ok(mut sites) = cashu_to_operator().lock() {
            sites.clear();
        }
        NGX_OK as ngx_int_t
    }

    unsafe extern "C" fn postconfiguration(cf: *mut ngx_conf_t) -> ngx_int_t {
        info!("🚀 Initializing L402 module handler");
        let cmcf: *mut ngx::ffi::ngx_http_core_main_conf_t =
            NgxHttpCoreModule::main_conf_mut(&*cf).expect("http core main conf") as *mut _;
        let h = ngx_array_push(
            &mut (*cmcf).phases[ngx_http_phases_NGX_HTTP_ACCESS_PHASE as usize].handlers,
        ) as *mut ngx_http_handler_pt;

        if h.is_null() {
            return NGX_ERROR as ngx_int_t;
        }
        // set an access phase handler for l402 (after location matching and rewrite)
        *h = Some(l402_access_handler_wrapper);

        // Register the cross-worker metrics shared-memory zone. Failure is
        // non-fatal: metrics fall back to per-worker counters (issue #105).
        register_metrics_shm(cf);

        // Every location is merged by now.
        let sites = std::mem::take(
            &mut *cashu_to_operator()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        if !sites.is_empty() {
            let backend = std::env::var("LN_CLIENT_TYPE").unwrap_or_else(|_| "LNURL".to_string());
            eprintln!(
                "ngx_l402: l402_lnurl_addr at {} sends Lightning to that address, but with \
                 LN_CLIENT_TYPE={backend} Cashu paid on those routes is redeemed to the \
                 operator. Per-route Cashu payouts need LN_CLIENT_TYPE=LNURL.",
                sites.join(", ")
            );
        }

        NGX_OK as ngx_int_t
    }
}

/// Name of the metrics shared-memory zone. nginx stores the pointer, so it must
/// have `'static` lifetime; `ngx_string!` points at a NUL-terminated literal.
static mut METRICS_SHM_NAME: ngx_str_t = ngx_string!("l402_metrics");

/// Size of the metrics shared-memory zone. The block itself is tiny (a magic
/// header + a fixed array of counters), but nginx needs room for the slab
/// pool's own bookkeeping; 32 KiB is comfortably above the minimum on any page
/// size while staying negligible.
const METRICS_SHM_SIZE: usize = 32 * 1024;

/// Register the metrics shared-memory zone during HTTP postconfiguration so its
/// counters are shared across all worker processes (issue #105).
///
/// nginx allocates the zone in the master *before* it forks workers and maps it
/// at the same address in every worker, so a single counter block is visible to
/// all of them. The actual block is allocated and installed in
/// [`metrics_shm_init`], which nginx invokes once the segment exists.
///
/// On any failure we log and return without installing a shared block; the
/// `metrics` module then keeps using its process-local fallback, preserving the
/// pre-existing per-worker behaviour rather than crashing.
unsafe fn register_metrics_shm(cf: *mut ngx_conf_t) {
    let tag = ::core::ptr::addr_of!(ngx_http_l402_module) as *mut c_void;
    let zone = ngx_shared_memory_add(
        cf,
        ::core::ptr::addr_of_mut!(METRICS_SHM_NAME),
        METRICS_SHM_SIZE,
        tag,
    );
    if zone.is_null() {
        error!("⚠️ l402_metrics: could not add shared memory zone; metrics will be per-worker");
        return;
    }
    // nginx calls this once the segment is created (master, before fork).
    (*zone).init = Some(metrics_shm_init);
    // Leave `noreuse` at 0 so counters survive `nginx -s reload`.
}

/// Shared-memory zone init callback. Runs single-threaded in the master process
/// before workers fork. Allocates (or reuses) the counter block from the zone's
/// slab pool and installs it as the active store via [`metrics::install_shared`],
/// so every forked worker inherits the pointer.
unsafe extern "C" fn metrics_shm_init(zone: *mut ngx_shm_zone_t, data: *mut c_void) -> ngx_int_t {
    // Reload carry-over: nginx passes the previous cycle's zone data so counters
    // persist across `nginx -s reload`.
    if !data.is_null() {
        let block = data as *mut metrics::MetricsBlock;
        if !metrics::magic_matches(block) {
            metrics::init_in_place(block);
        }
        (*zone).data = data;
        metrics::install_shared(block);
        return NGX_OK as ngx_int_t;
    }

    let shpool = (*zone).shm.addr as *mut ngx_slab_pool_t;
    if shpool.is_null() {
        error!("⚠️ l402_metrics: shared zone has no slab pool; metrics will be per-worker");
        return NGX_ERROR as ngx_int_t;
    }

    // Segment inherited from a prior process image (e.g. binary upgrade): the
    // slab pool already holds our block via its `data` pointer.
    if (*zone).shm.exists != 0 {
        let block = (*shpool).data as *mut metrics::MetricsBlock;
        if block.is_null() {
            error!("⚠️ l402_metrics: inherited zone missing counter block");
            return NGX_ERROR as ngx_int_t;
        }
        if !metrics::magic_matches(block) {
            metrics::init_in_place(block);
        }
        (*zone).data = block as *mut c_void;
        metrics::install_shared(block);
        return NGX_OK as ngx_int_t;
    }

    // Fresh zone: allocate the counter block from the slab pool. `ngx_slab_alloc`
    // takes the pool mutex internally — correct here (and the same call
    // `ngx_http_limit_req` uses in its init_zone), even though this runs
    // single-threaded in the master before fork.
    let raw = ngx_slab_alloc(shpool, metrics::BLOCK_SIZE);
    if raw.is_null() {
        error!("⚠️ l402_metrics: slab allocation failed; metrics will be per-worker");
        return NGX_ERROR as ngx_int_t;
    }
    if !(raw as usize).is_multiple_of(metrics::BLOCK_ALIGN) {
        // Should not happen (slab slots are at least word-aligned), but writing
        // an AtomicU64 array through a misaligned pointer would be UB.
        error!("⚠️ l402_metrics: slab allocation misaligned; metrics will be per-worker");
        return NGX_ERROR as ngx_int_t;
    }
    let block = raw as *mut metrics::MetricsBlock;
    metrics::init_in_place(block);
    (*shpool).data = block as *mut c_void;
    (*zone).data = block as *mut c_void;
    metrics::install_shared(block);
    NGX_OK as ngx_int_t
}

unsafe impl HttpModuleLocationConf for L402Module {
    type LocationConf = ModuleConfig;
}

unsafe impl HttpModuleMainConf for L402Module {
    type MainConf = ();
}

unsafe impl HttpModuleServerConf for L402Module {
    type ServerConf = ();
}

#[derive(Debug, Default)]
pub struct ModuleConfig {
    // `None` means unset (inherit from the parent scope); `Some(false)` is an
    // explicit `l402 off;`, which stops a parent `on` from reaching this
    // location. Off when never set anywhere.
    enable: Option<bool>,
    // HTTP methods (uppercase) exempt from the paywall for this location, set via
    // `l402_exempt_methods HEAD;`. Exempt requests pass through unpaywalled — e.g.
    // an informational `HEAD` presence check that should not require payment.
    // Empty = every method is paywalled.
    exempt_methods: Vec<String>,
    amount_msat: i64,
    // `l402_amount_msat_per_mib`: price by size, never below `amount_msat`.
    // The size is the request body's, or with `size_from` the upstream's.
    amount_msat_per_mib: Option<i64>,
    // `l402_size_from`: the base URL asked `HEAD <url><path>` for a size.
    size_from: Option<String>,
    macaroon_timeout: i64,
    // Opt-in location-scoped ("realm") caveat. When set via `l402_realm "name"`,
    // the minted macaroon binds to `Realm = name` + the HTTP method instead of
    // the exact request path, so one payment authorizes every path this location
    // serves (pair with l402_macaroon_timeout). `None` = default exact-path binding.
    realm: Option<String>,
    lnurl_addr: Option<String>,
    // Name given to `l402_tenant_ref`. `merge` resolves it into `lnurl_addr`,
    // so everything downstream sees an address exactly as with `l402_lnurl_addr`.
    tenant_ref: Option<String>,
    // "file:line" of this location's `l402_lnurl_addr` or `l402_tenant_ref`,
    // or of the parent's when inherited with it. `merge` runs after nginx has
    // left the line, so its errors would otherwise not say where they are.
    lnurl_at: Option<String>,
    // (max_requests, window_secs): e.g. (5, 60) means 5 invoices per minute per IP per route.
    // None means rate limiting is disabled for this location.
    invoice_rate_limit: Option<(u32, u64)>,
    // Tri-state like `enable`, so `l402_auto_detect_payment off;` in an inner
    // location overrides `on` from the outer scope.
    auto_detect_payment: Option<bool>,
    // Shadow mode: evaluate pricing and generate challenges but never block
    // the request. Used for safe production rollouts. `None` means unset
    // (inherit from parent scope); `Some(false)` explicitly turns it off and
    // stops inheritance.
    dry_run: Option<bool>,
    // Whether a 402 carries the full HTML payment page. `None` means unset
    // (inherit from parent scope); `Some(false)` serves the challenge headers
    // with an empty body, for routes consumed by API clients and agents rather
    // than browsers. Defaults to on.
    payment_html: Option<bool>,
    // Structured JSON access logging (`l402_log_format json`). Tri-state like
    // dry_run so an inner location can force it off when an outer scope turned
    // it on. Unset everywhere means the default text logging — existing
    // deployments see no change.
    log_format_json: Option<bool>,
    // Skip single-use preimage replay check; one payment stays valid for the
    // macaroon lifetime (pair with l402_macaroon_timeout). `None` means unset
    // (inherit from parent scope); `Some(false)` explicitly turns it off and
    // stops inheritance. Defaults to false when never set anywhere.
    indefinite_access: Option<bool>,
    // When set via `l402_manifest_hide;`, this route is excluded from the
    // `.well-known/l402-services` capability manifest. The route is still gated as
    // normal — this just makes it not discoverable.
    manifest_hidden: bool,
    // `l402_mcp on;`: price and bind each MCP tool call by its `Mcp-Name`
    // header instead of treating every `POST` to the endpoint alike. Tri-state
    // like `enable`, so an inner location can turn it off.
    mcp: Option<bool>,
    // `l402_mcp_tool <name> <msat>|free;` lines. A tool without a line costs the
    // location's default price, so a new tool is never free by accident.
    mcp_tools: Vec<(String, McpToolPrice)>,
    // `l402_mcp_charge` methods. Empty means unset: `tools/call` only.
    mcp_charge: Vec<String>,
    // `l402_mcp_upstream_validates on;`: the operator's word that the upstream
    // rejects a request whose MCP headers disagree with its body. The client's
    // `MCP-Protocol-Version` cannot vouch for that, so `l402_mcp on` needs it.
    mcp_upstream_validates: Option<bool>,
    // `l402_mcp_legacy on;`: also serve clients older than the mirrored
    // headers, by reading the method and the tool from the request body.
    mcp_legacy: Option<bool>,
    // `l402_x_lightning on;`: also offer each 402's invoice in BUD-07's
    // `X-Lightning` header, and take the preimage back in it. Tri-state like
    // `enable`.
    x_lightning: Option<bool>,
}

impl ModuleConfig {
    /// `Some` only on an MCP location: the methods it charges, `tools/call`
    /// when `l402_mcp_charge` is unset.
    fn mcp_charged_methods(&self) -> Option<Vec<String>> {
        self.mcp.unwrap_or(false).then(|| {
            if self.mcp_charge.is_empty() {
                vec!["tools/call".to_string()]
            } else {
                self.mcp_charge.clone()
            }
        })
    }
}

/// The caveat key that binds an MCP token to the tool it was bought for.
const MCP_TOOL_CAVEAT: &str = "McpTool";
/// The caveat key that binds an MCP token to its MCP method, so a token for
/// `tools/call summarize` can't open `prompts/get summarize`.
const MCP_METHOD_CAVEAT: &str = "McpMethod";

pub static mut NGX_HTTP_L402_COMMANDS: [ngx_command_t; 27] = [
    ngx_command_t {
        name: ngx_string!("l402"),
        type_: (NGX_HTTP_LOC_CONF | NGX_CONF_TAKE1) as ngx_uint_t,
        set: Some(ngx_http_l402_set),
        conf: NGX_HTTP_LOC_CONF_OFFSET,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    ngx_command_t {
        name: ngx_string!("l402_amount_msat_default"),
        type_: (NGX_HTTP_LOC_CONF | NGX_CONF_TAKE1) as ngx_uint_t,
        set: Some(ngx_http_l402_amount_set),
        conf: NGX_HTTP_LOC_CONF_OFFSET,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    ngx_command_t {
        name: ngx_string!("l402_amount_msat_per_mib"),
        type_: (NGX_HTTP_LOC_CONF | NGX_CONF_TAKE1) as ngx_uint_t,
        set: Some(ngx_http_l402_per_mib_set),
        conf: NGX_HTTP_LOC_CONF_OFFSET,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    ngx_command_t {
        name: ngx_string!("l402_size_from"),
        type_: (NGX_HTTP_LOC_CONF | NGX_CONF_TAKE1) as ngx_uint_t,
        set: Some(ngx_http_l402_size_from_set),
        conf: NGX_HTTP_LOC_CONF_OFFSET,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    ngx_command_t {
        name: ngx_string!("l402_macaroon_timeout"),
        type_: (NGX_HTTP_LOC_CONF | NGX_CONF_TAKE1) as ngx_uint_t,
        set: Some(ngx_http_l402_timeout_set),
        conf: NGX_HTTP_LOC_CONF_OFFSET,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    ngx_command_t {
        name: ngx_string!("l402_lnurl_addr"),
        type_: (NGX_HTTP_LOC_CONF | NGX_CONF_TAKE1) as ngx_uint_t,
        set: Some(ngx_http_l402_lnurl_set),
        conf: NGX_HTTP_LOC_CONF_OFFSET,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    // http-level only. `conf` is the http-level location conf, as for
    // `l402_auto_detect_payment`; the handler ignores it and writes to
    // TENANT_REGISTRY.
    ngx_command_t {
        name: ngx_string!("l402_tenant"),
        type_: (NGX_HTTP_MAIN_CONF | NGX_CONF_1MORE) as ngx_uint_t,
        set: Some(ngx_http_l402_tenant_set),
        conf: NGX_HTTP_LOC_CONF_OFFSET,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    ngx_command_t {
        name: ngx_string!("l402_tenant_ref"),
        type_: (NGX_HTTP_LOC_CONF | NGX_CONF_TAKE1) as ngx_uint_t,
        set: Some(ngx_http_l402_tenant_ref_set),
        conf: NGX_HTTP_LOC_CONF_OFFSET,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    ngx_command_t {
        name: ngx_string!("l402_invoice_rate_limit"),
        type_: (NGX_HTTP_LOC_CONF | NGX_CONF_TAKE1) as ngx_uint_t,
        set: Some(ngx_http_l402_invoice_rate_limit_set),
        conf: NGX_HTTP_LOC_CONF_OFFSET,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    ngx_command_t {
        name: ngx_string!("l402_auto_detect_payment"),
        type_: (NGX_HTTP_MAIN_CONF | NGX_HTTP_SRV_CONF | NGX_HTTP_LOC_CONF | NGX_CONF_TAKE1)
            as ngx_uint_t,
        set: Some(ngx_http_l402_auto_detect_payment_set),
        conf: NGX_HTTP_LOC_CONF_OFFSET,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    ngx_command_t {
        name: ngx_string!("l402_dry_run"),
        type_: (NGX_HTTP_LOC_CONF | NGX_CONF_TAKE1) as ngx_uint_t,
        set: Some(ngx_http_l402_dry_run_set),
        conf: NGX_HTTP_LOC_CONF_OFFSET,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    ngx_command_t {
        name: ngx_string!("l402_metrics"),
        type_: (NGX_HTTP_LOC_CONF | NGX_CONF_NOARGS) as ngx_uint_t,
        set: Some(ngx_http_l402_metrics_set),
        conf: NGX_HTTP_LOC_CONF_OFFSET,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    ngx_command_t {
        name: ngx_string!("l402_manifest"),
        type_: (NGX_HTTP_LOC_CONF | NGX_CONF_NOARGS) as ngx_uint_t,
        set: Some(ngx_http_l402_manifest_set),
        conf: NGX_HTTP_LOC_CONF_OFFSET,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    ngx_command_t {
        name: ngx_string!("l402_manifest_hide"),
        type_: (NGX_HTTP_LOC_CONF | NGX_CONF_NOARGS) as ngx_uint_t,
        set: Some(ngx_http_l402_manifest_hide_set),
        conf: NGX_HTTP_LOC_CONF_OFFSET,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    ngx_command_t {
        name: ngx_string!("l402_indefinite_access"),
        type_: (NGX_HTTP_LOC_CONF | NGX_CONF_TAKE1) as ngx_uint_t,
        set: Some(ngx_http_l402_indefinite_access_set),
        conf: NGX_HTTP_LOC_CONF_OFFSET,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    ngx_command_t {
        name: ngx_string!("l402_realm"),
        type_: (NGX_HTTP_LOC_CONF | NGX_CONF_TAKE1) as ngx_uint_t,
        set: Some(ngx_http_l402_realm_set),
        conf: NGX_HTTP_LOC_CONF_OFFSET,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    ngx_command_t {
        name: ngx_string!("l402_log_format"),
        type_: (NGX_HTTP_LOC_CONF | NGX_CONF_TAKE1) as ngx_uint_t,
        set: Some(ngx_http_l402_log_format_set),
        conf: NGX_HTTP_LOC_CONF_OFFSET,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    ngx_command_t {
        name: ngx_string!("l402_payment_html"),
        type_: (NGX_HTTP_LOC_CONF | NGX_CONF_TAKE1) as ngx_uint_t,
        set: Some(ngx_http_l402_payment_html_set),
        conf: NGX_HTTP_LOC_CONF_OFFSET,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    ngx_command_t {
        name: ngx_string!("l402_exempt_methods"),
        type_: (NGX_HTTP_LOC_CONF | NGX_CONF_1MORE) as ngx_uint_t,
        set: Some(ngx_http_l402_exempt_methods_set),
        conf: NGX_HTTP_LOC_CONF_OFFSET,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    ngx_command_t {
        name: ngx_string!("l402_info_endpoint"),
        type_: (NGX_HTTP_LOC_CONF | NGX_CONF_NOARGS) as ngx_uint_t,
        set: Some(ngx_http_l402_info_endpoint_set),
        conf: NGX_HTTP_LOC_CONF_OFFSET,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    ngx_command_t {
        name: ngx_string!("l402_mcp"),
        type_: (NGX_HTTP_LOC_CONF | NGX_CONF_TAKE1) as ngx_uint_t,
        set: Some(ngx_http_l402_mcp_set),
        conf: NGX_HTTP_LOC_CONF_OFFSET,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    ngx_command_t {
        name: ngx_string!("l402_mcp_tool"),
        type_: (NGX_HTTP_LOC_CONF | NGX_CONF_TAKE2) as ngx_uint_t,
        set: Some(ngx_http_l402_mcp_tool_set),
        conf: NGX_HTTP_LOC_CONF_OFFSET,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    ngx_command_t {
        name: ngx_string!("l402_mcp_charge"),
        type_: (NGX_HTTP_LOC_CONF | NGX_CONF_1MORE) as ngx_uint_t,
        set: Some(ngx_http_l402_mcp_charge_set),
        conf: NGX_HTTP_LOC_CONF_OFFSET,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    ngx_command_t {
        name: ngx_string!("l402_mcp_upstream_validates"),
        type_: (NGX_HTTP_LOC_CONF | NGX_CONF_TAKE1) as ngx_uint_t,
        set: Some(ngx_http_l402_mcp_upstream_validates_set),
        conf: NGX_HTTP_LOC_CONF_OFFSET,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    ngx_command_t {
        name: ngx_string!("l402_mcp_legacy"),
        type_: (NGX_HTTP_LOC_CONF | NGX_CONF_TAKE1) as ngx_uint_t,
        set: Some(ngx_http_l402_mcp_legacy_set),
        conf: NGX_HTTP_LOC_CONF_OFFSET,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    ngx_command_t {
        name: ngx_string!("l402_x_lightning"),
        type_: (NGX_HTTP_LOC_CONF | NGX_CONF_TAKE1) as ngx_uint_t,
        set: Some(ngx_http_l402_x_lightning_set),
        conf: NGX_HTTP_LOC_CONF_OFFSET,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    ngx_command_t::empty(),
];

pub static NGX_HTTP_L402_MODULE_CTX: ngx_http_module_t = ngx_http_module_t {
    preconfiguration: Some(L402Module::preconfiguration),
    postconfiguration: Some(L402Module::postconfiguration),
    create_main_conf: Some(L402Module::create_main_conf),
    init_main_conf: Some(L402Module::init_main_conf),
    create_srv_conf: Some(L402Module::create_srv_conf),
    merge_srv_conf: Some(L402Module::merge_srv_conf),
    create_loc_conf: Some(L402Module::create_loc_conf),
    merge_loc_conf: Some(L402Module::merge_loc_conf),
};

// Generate the `ngx_modules` table with exported modules.
// This feature is required to build a 'cdylib' dynamic module outside of the NGINX buildsystem.
#[cfg(feature = "export-modules")]
ngx::ngx_modules!(ngx_http_l402_module);

#[used]
#[allow(non_upper_case_globals)]
#[cfg_attr(not(feature = "export-modules"), no_mangle)]
pub static mut ngx_http_l402_module: ngx_module_t = ngx_module_t {
    ctx_index: ngx_uint_t::MAX,
    index: ngx_uint_t::MAX,
    name: std::ptr::null_mut(),
    spare0: 0,
    spare1: 0,
    version: nginx_version as ngx_uint_t,
    signature: NGX_RS_MODULE_SIGNATURE.as_ptr() as *const c_char,

    ctx: &NGX_HTTP_L402_MODULE_CTX as *const _ as *mut c_void,
    commands: unsafe { &NGX_HTTP_L402_COMMANDS[0] as *const _ as *mut _ },
    type_: NGX_HTTP_MODULE as usize,

    init_master: None,
    init_module: Some(init_module as unsafe extern "C" fn(*mut ngx_cycle_s) -> isize),
    init_process: Some(init_process as unsafe extern "C" fn(*mut ngx_cycle_s) -> isize),
    init_thread: None,
    exit_thread: None,
    exit_process: None,
    exit_master: None,

    spare_hook0: 0,
    spare_hook1: 0,
    spare_hook2: 0,
    spare_hook3: 0,
    spare_hook4: 0,
    spare_hook5: 0,
    spare_hook6: 0,
    spare_hook7: 0,
};

impl Merge for ModuleConfig {
    fn merge(&mut self, prev: &ModuleConfig) -> Result<(), MergeConfigError> {
        // Read before inheriting, so the check below fires only for a location
        // that turned MCP on itself, not for every child of one.
        let mcp_set_here = self.mcp == Some(true);
        // Child wins if set: `l402 off;` in an inner location must free it
        // even when the outer scope charges.
        if self.enable.is_none() {
            self.enable = prev.enable;
        }
        if prev.amount_msat > 0 && self.amount_msat == 0 {
            self.amount_msat = prev.amount_msat;
        }
        if prev.macaroon_timeout > 0 && self.macaroon_timeout == 0 {
            self.macaroon_timeout = prev.macaroon_timeout;
        }
        if self.amount_msat_per_mib.is_none() {
            self.amount_msat_per_mib = prev.amount_msat_per_mib;
        }
        if self.size_from.is_none() {
            self.size_from = prev.size_from.clone();
        }
        // A size is only read to price by it, so alone it would change nothing.
        if self.size_from.is_some() && self.amount_msat_per_mib.is_none() {
            eprintln!(
                "ngx_l402: l402_size_from needs l402_amount_msat_per_mib, set here or inherited."
            );
            return Err(MergeConfigError::NoValue);
        }
        // The payout destination is one setting with two spellings. A location
        // that names either one replaces the parent's destination entirely;
        // one that names neither inherits both.
        //
        // Resolved here rather than in the directive handler because nginx
        // parses all of `http {}` before merging, so a tenant may be defined
        // after the location that references it.
        if let Some(id) = self.tenant_ref.as_deref() {
            // Both setters record `lnurl_at`, so it is set whenever a ref is.
            let at = self.lnurl_at.as_deref().unwrap_or_default();
            if self.lnurl_addr.is_some() {
                eprintln!(
                    "ngx_l402: {at}: l402_tenant_ref \"{id}\" and l402_lnurl_addr are both \
                     set in one location; keep one."
                );
                return Err(MergeConfigError::NoValue);
            }
            let registry = tenant_registry()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match registry.resolve(id) {
                Ok(tenant) => self.lnurl_addr = Some(tenant.lnurl_addr.clone()),
                Err(e) => {
                    eprintln!("ngx_l402: {at}: l402_tenant_ref: {e}");
                    return Err(MergeConfigError::NoValue);
                }
            }
        } else if self.lnurl_addr.is_none() {
            self.lnurl_addr = prev.lnurl_addr.clone();
            self.tenant_ref = prev.tenant_ref.clone();
            self.lnurl_at = prev.lnurl_at.clone();
        }
        if self.realm.is_none() && prev.realm.is_some() {
            self.realm = prev.realm.clone();
        }
        if self.invoice_rate_limit.is_none() {
            self.invoice_rate_limit = prev.invoice_rate_limit;
        }
        if self.auto_detect_payment.is_none() {
            self.auto_detect_payment = prev.auto_detect_payment;
        }
        // Standard "child wins if set" merge — `l402_dry_run off;` in an inner
        // location overrides `l402_dry_run on;` on the outer scope.
        if self.dry_run.is_none() {
            self.dry_run = prev.dry_run;
        }
        if self.payment_html.is_none() {
            self.payment_html = prev.payment_html;
        }
        if self.log_format_json.is_none() {
            self.log_format_json = prev.log_format_json;
        }
        if self.exempt_methods.is_empty() && !prev.exempt_methods.is_empty() {
            self.exempt_methods = prev.exempt_methods.clone();
        }
        if prev.manifest_hidden {
            self.manifest_hidden = true;
        }
        // Same "child wins if set" merge as dry_run: `l402_indefinite_access off;`
        // in an inner location must override `on` from the outer scope, or the
        // route silently loses the preimage replay check it explicitly asked for.
        if self.indefinite_access.is_none() {
            self.indefinite_access = prev.indefinite_access;
        }
        if self.mcp.is_none() {
            self.mcp = prev.mcp;
        }
        if self.mcp_tools.is_empty() && !prev.mcp_tools.is_empty() {
            self.mcp_tools = prev.mcp_tools.clone();
        }
        if self.mcp_charge.is_empty() && !prev.mcp_charge.is_empty() {
            self.mcp_charge = prev.mcp_charge.clone();
        }
        if self.mcp_upstream_validates.is_none() {
            self.mcp_upstream_validates = prev.mcp_upstream_validates;
        }
        if self.mcp_legacy.is_none() {
            self.mcp_legacy = prev.mcp_legacy;
        }
        if self.x_lightning.is_none() {
            self.x_lightning = prev.x_lightning;
        }
        // `l402_mcp on` only changes how a paywalled location prices requests.
        // Without `l402 on` it would leave the endpoint free while reading as
        // charged, so refuse it.
        if mcp_set_here && !self.enable.unwrap_or(false) {
            eprintln!(
                "ngx_l402: l402_mcp on needs l402 on for this location, set here or inherited; \
                 without it every MCP request passes free."
            );
            return Err(MergeConfigError::NoValue);
        }
        // The tool comes from headers only the upstream checks against the
        // body. Without the operator's word that it does, every request would
        // be refused at runtime, so refuse the config instead.
        if self.mcp == Some(true)
            && self.enable.unwrap_or(false)
            && self.mcp_upstream_validates != Some(true)
        {
            eprintln!(
                "ngx_l402: l402_mcp on needs l402_mcp_upstream_validates on: tools are read \
                 from the Mcp-Method and Mcp-Name headers, which only the upstream checks \
                 against the request body. Declare it once the upstream enforces that check."
            );
            return Err(MergeConfigError::NoValue);
        }
        // A realm token carries one preimage to every path in the realm. The
        // first request claims it and the replay check rejects the rest, so
        // without indefinite access the operator has sold exactly one request.
        // env_logger is not up during config parse — stderr is what nginx shows.
        if self.enable.unwrap_or(false)
            && self.realm.is_some()
            && !self.indefinite_access.unwrap_or(false)
        {
            eprintln!(
                "ngx_l402: l402_realm requires l402_indefinite_access on. Without it the \
                 realm token is accepted once and every later request in the realm is \
                 rejected as a replay."
            );
            return Err(MergeConfigError::NoValue);
        }
        // An `X-Lightning` proof is the bare preimage; what it paid for is in
        // the macaroon kept in Redis since its invoice was issued. Without
        // Redis no 402 could offer the header, and the directive would quietly
        // do nothing.
        if self.enable.unwrap_or(false)
            && self.x_lightning.unwrap_or(false)
            && !std::env::var("REDIS_URL").is_ok_and(|url| !url.trim().is_empty())
        {
            eprintln!(
                "ngx_l402: l402_x_lightning on needs REDIS_URL, where each invoice's \
                 macaroon waits for the preimage that comes back in X-Lightning."
            );
            return Err(MergeConfigError::NoValue);
        }
        let cashu_on = std::env::var("CASHU_ECASH_SUPPORT")
            .map(|v| v.trim().eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        // Lightning invoices go to the location's address on any backend, but
        // Cashu is redeemed per tenant only in LNURL mode (the same test as
        // `cashu::is_multi_tenant_enabled`). Elsewhere the tenant is paid for
        // Lightning and the operator keeps the Cashu. `l402_tenant_ref` refuses
        // that; `l402_lnurl_addr` only warns, so configs that already start keep
        // starting.
        let backend = std::env::var("LN_CLIENT_TYPE").unwrap_or_else(|_| "LNURL".to_string());
        if self.enable.unwrap_or(false)
            && self.lnurl_addr.is_some()
            && cashu_on
            && backend != "LNURL"
        {
            // Read after the destination is merged, so an inherited address
            // reports the parent's line rather than none.
            let at = self.lnurl_at.clone().unwrap_or_default();
            if let Some(id) = &self.tenant_ref {
                eprintln!(
                    "ngx_l402: {at}: l402_tenant_ref \"{id}\" needs LN_CLIENT_TYPE=LNURL while \
                     CASHU_ECASH_SUPPORT is on. With LN_CLIENT_TYPE={backend}, Cashu paid on \
                     this route is redeemed to the operator, not the tenant."
                );
                return Err(MergeConfigError::NoValue);
            }
            // Nested locations inherit the site with the address, so each
            // directive is listed once however many locations it reaches.
            let mut sites = cashu_to_operator()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !sites.contains(&at) {
                sites.push(at);
            }
        }
        // NUT-24's `a` is a whole number of sats, so a sub-sat price is
        // advertised rounded up while Lightning still charges it exactly. Not
        // an error — the route works — but the two payment paths quietly
        // disagree on price, which an operator should hear about once.
        if self.enable.unwrap_or(false) && cashu_on && self.amount_msat % 1000 != 0 {
            eprintln!(
                "ngx_l402: price {} msat is not a whole number of sats; Cashu clients are \
                 asked for {} sat while Lightning is charged {} msat.",
                self.amount_msat,
                (self.amount_msat + 999) / 1000,
                self.amount_msat
            );
        }
        Ok(())
    }
}

/// Map nginx's `r->method` bitmask to the canonical uppercase string used in
/// the `RequestMethod` macaroon caveat. Falls back to `"UNKNOWN"` for methods
/// nginx didn't recognise; both sides of the protocol see the same fallback,
/// so the binding still excludes cross-method replay between recognised
/// methods (the only ones a typical client will use).
fn method_caveat_value(method: u32) -> &'static str {
    match method {
        m if m == NGX_HTTP_GET => "GET",
        m if m == NGX_HTTP_HEAD => "HEAD",
        m if m == NGX_HTTP_POST => "POST",
        m if m == NGX_HTTP_PUT => "PUT",
        m if m == NGX_HTTP_DELETE => "DELETE",
        m if m == NGX_HTTP_OPTIONS => "OPTIONS",
        m if m == NGX_HTTP_PATCH => "PATCH",
        m if m == NGX_HTTP_TRACE => "TRACE",
        m if m == NGX_HTTP_MKCOL => "MKCOL",
        m if m == NGX_HTTP_COPY => "COPY",
        m if m == NGX_HTTP_MOVE => "MOVE",
        m if m == NGX_HTTP_PROPFIND => "PROPFIND",
        m if m == NGX_HTTP_PROPPATCH => "PROPPATCH",
        m if m == NGX_HTTP_LOCK => "LOCK",
        m if m == NGX_HTTP_UNLOCK => "UNLOCK",
        _ => "UNKNOWN",
    }
}

/// Build the [`RequestBinding`] for a request from nginx config. Realm mode
/// (opt-in via `l402_realm`) binds the token to a named protection space + HTTP
/// method; otherwise the exact request path + method (the default).
///
/// The caveat *construction and enforcement* — including the auth-bypass guard —
/// live in `l402_middleware` (`caveats::RequestBinding`), shared with every L402
/// consumer. This adapter only picks the scope from nginx-specific config.
fn request_binding(
    realm: Option<&str>,
    request_path: &str,
    request_method: &str,
) -> RequestBinding {
    match realm {
        Some(name) => RequestBinding::realm(name, request_method),
        None => RequestBinding::path(request_path, request_method),
    }
}

/// Whether `mac` was bought for at least `price_msat`. Only checked where
/// `unbound_msat` is set; see [`ngx_l402_core::token_covers`].
fn token_pays(mac: &macaroon::Macaroon, price_msat: i64, unbound_msat: Option<i64>) -> bool {
    let Some(unbound_msat) = unbound_msat else {
        return true;
    };
    let predicates = mac
        .first_party_caveats()
        .into_iter()
        .filter_map(|c| match c {
            macaroon::Caveat::FirstParty(fp) => Some(fp.predicate().0),
            macaroon::Caveat::ThirdParty(_) => None,
        });
    ngx_l402_core::token_covers(predicates, price_msat, unbound_msat)
}

/// How long `l402_size_from` may take to answer.
const SIZE_TIMEOUT: Duration = Duration::from_secs(5);

/// This worker's client for `l402_size_from`, built on first use, so it only
/// ever holds this worker's connections.
static SIZE_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

/// The bytes a size-priced request is charged for: the size `l402_size_from`
/// gives for its path at `size_url`, else its body's `Content-Length`. An
/// `Err` is the status to answer with.
fn request_bytes(size_url: Option<&str>, content_length: i64) -> Result<u64, isize> {
    let Some(url) = size_url else {
        // A body of undeclared length could be any size.
        return u64::try_from(content_length).map_err(|_| 411);
    };
    let client = match SIZE_CLIENT.get() {
        Some(client) => client,
        None => {
            // A redirect would price another resource than the one served.
            let built = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .timeout(SIZE_TIMEOUT)
                .build();
            match built {
                Ok(client) => SIZE_CLIENT.get_or_init(|| client),
                Err(e) => {
                    error!("❌ l402_size_from: can't build an HTTP client: {}", e);
                    return Err(503);
                }
            }
        }
    };
    let rt = get_handler_runtime();
    // A panic must not unwind across the FFI boundary.
    let answer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        rt.block_on(async {
            let resp = client.head(url).send().await?;
            // Not `content_length()`: for a HEAD it reports the empty body.
            let length = resp
                .headers()
                .get(reqwest::header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            Ok::<_, reqwest::Error>((resp.status().as_u16(), length))
        })
    }));
    match answer {
        Ok(Ok((status, length))) => ngx_l402_core::size_from_head(status, length.as_deref())
            .map_err(|e| {
                error!("❌ l402_size_from: HEAD {} {}", url, e);
                503
            }),
        Ok(Err(e)) => {
            error!("❌ l402_size_from: HEAD {} failed: {}", url, e);
            Err(503)
        }
        Err(_) => {
            error!("❌ Panic in l402_size_from lookup; returning 503");
            Err(503)
        }
    }
}

/// Whether `r` is a HEAD request.
///
/// Not `header_only()`: nginx 1.30 puts an `in_port_t port` right before the
/// request bitfields, and nginx-sys 0.5 places most of them two bits early, so
/// `header_only()` reads `pipeline` and `set_header_only` writes it.
///
/// # Safety
/// `r` must be valid. Call it before borrowing `r` as a `Request`.
unsafe fn is_head(r: *const ngx_http_request_t) -> bool {
    unsafe { (*r).method == NGX_HTTP_HEAD as ngx_uint_t }
}

/// Send a full HTTP response (status + body) from within an access-phase
/// handler. Mirrors the pattern used by `l402_metrics_content_handler`.
///
/// Returns the value to pass straight back to nginx (an `ngx_int_t` / `isize`).
///
/// # Safety
/// `r` must be the non-null, valid request pointer supplied by nginx.
unsafe fn send_html_response(r: *mut ngx_http_request_t, status: u16, body: String) -> isize {
    unsafe { send_response(r, status, body, "text/html; charset=utf-8") }
}

/// [`send_html_response`] with a JSON body, for MCP clients.
///
/// # Safety
/// `r` must be the non-null, valid request pointer supplied by nginx.
unsafe fn send_json_response(r: *mut ngx_http_request_t, status: u16, body: String) -> isize {
    unsafe { send_response(r, status, body, "application/json; charset=utf-8") }
}

/// # Safety
/// `r` must be the non-null, valid request pointer supplied by nginx.
unsafe fn send_response(
    r: *mut ngx_http_request_t,
    status: u16,
    body: String,
    content_type: &str,
) -> isize {
    let rc = unsafe { ngx_http_discard_request_body(r) };
    if rc != NGX_OK as ngx_int_t {
        return rc as isize;
    }

    let body_len = body.len();
    let head = unsafe { is_head(r) };
    let req = unsafe { Request::from_ngx_http_request(r) };
    let pool = req.pool();

    let Some(mut buf) = pool.create_buffer_from_str(&body) else {
        return NGX_HTTP_INTERNAL_SERVER_ERROR as isize;
    };
    buf.set_last_buf(true);
    buf.set_last_in_chain(true);

    let chain = pool.alloc_type::<ngx_chain_t>();
    if chain.is_null() {
        return NGX_HTTP_INTERNAL_SERVER_ERROR as isize;
    }
    unsafe {
        (*chain).buf = buf.as_ngx_buf_mut();
        (*chain).next = std::ptr::null_mut();
    }

    req.set_status(HTTPStatus(status as usize));
    req.set_content_length_n(body_len);
    let _ = req.add_header_out("Content-Type", content_type);

    let send_status = req.send_header();
    if send_status.0 == NGX_ERROR as ngx_int_t || send_status.0 > NGX_OK as ngx_int_t {
        return send_status.0;
    }

    // HEAD has no body: finalize and return NGX_DONE like the body path.
    // Returning send_header's NGX_OK instead reads as "access granted" in the
    // access phase, leaking the request past the sent header (fail-open).
    if head {
        unsafe { ngx_http_finalize_request(r, send_status.0) };
        return NGX_DONE as isize;
    }

    let rc = unsafe { req.output_filter(&mut *chain).0 };
    // Finalize the request and return NGX_DONE. Returning the raw output_filter
    // result (NGX_OK on success) from an ACCESS-phase handler means "access
    // granted — continue to the content phase", i.e. proxy_pass: the module would
    // both write this response AND forward the request upstream, so an unpaid
    // request intermittently leaked to the backend ("header already sent", then a
    // stall until the upstream read timeout → 502) — a paywall fail-open.
    // NGX_DONE tells the phase engine we have taken ownership of the request.
    unsafe { ngx_http_finalize_request(r, rc) };
    NGX_DONE as isize
}

/// Send `status` with its already-attached headers and no body.
///
/// A bare `return 402` would get nginx's built-in error page. Sending the
/// header ourselves avoids it; `Content-Length: 0` keeps the body empty, and an
/// empty last buffer ends the response (HEAD's header already does).
/// Returns `NGX_DONE` for the reason `send_html_response` does.
///
/// # Safety
/// `r` must be the valid, non-null request pointer nginx passed to the handler.
unsafe fn send_empty_response(r: *mut ngx_http_request_t, status: u16) -> isize {
    let rc = unsafe { ngx_http_discard_request_body(r) };
    if rc != NGX_OK as ngx_int_t {
        return rc as isize;
    }

    let head = unsafe { is_head(r) };
    let req = unsafe { Request::from_ngx_http_request(r) };
    req.set_status(HTTPStatus(status as usize));
    req.set_content_length_n(0);

    let mut rc = req.send_header().0;
    if rc == NGX_ERROR as ngx_int_t || rc > NGX_OK as ngx_int_t {
        return rc;
    }
    if !head {
        rc = unsafe { ngx_http_send_special(r, NGX_HTTP_LAST as ngx_uint_t) };
    }
    unsafe { ngx_http_finalize_request(r, rc) };
    NGX_DONE as isize
}

// Per-worker scratch slot used by `l402_access_handler` to report *which*
// payment method satisfied a successful verification. The wrapper consumes it
// only in enforce mode (after the dry-run early return) so shadow traffic
// doesn't pollute `l402_payments_lightning_total` / `l402_payments_cashu_total`
// and the invariant `valid = lightning + cashu` holds.
#[derive(Clone, Copy)]
enum PaymentMethod {
    Lightning,
    Cashu,
}

thread_local! {
    static LAST_PAYMENT_METHOD: std::cell::Cell<Option<PaymentMethod>> =
        const { std::cell::Cell::new(None) };
    // Why `l402_access_handler` refused a Cashu token, for the wrapper to send
    // as `X-Reason` when the token came in `X-Cashu`.
    static LAST_CASHU_REASON: std::cell::Cell<Option<&'static str>> =
        const { std::cell::Cell::new(None) };
}

/// Every `Mcp-Method`, `Mcp-Name` and `MCP-Protocol-Version` value of one
/// request, owned so they outlive the header iterator.
struct McpRequestHeaders {
    method: Vec<String>,
    name: Vec<String>,
    version: Vec<String>,
    /// The first `Mcp-Method` or `Mcp-Name` whose value isn't UTF-8, by its
    /// header name. Only a request classified from its headers is refused for
    /// it: an older client is read from its body and these headers are not
    /// consulted.
    undecodable: Option<&'static str>,
    /// A `Content-Encoding` other than `identity`. The body classifier reads
    /// the bytes as sent, while an upstream may inflate them first
    /// (body-parser does), so an encoded body from an older client is refused.
    encoded: bool,
    /// Every `Content-Type` line is `application/json`, optionally with
    /// `charset=utf-8`, and there is at least one. The body classifier reads
    /// UTF-8, while an upstream may decode the body with a declared charset
    /// first (body-parser takes any `utf-*`, `utf-7` included).
    json_utf8: bool,
}

impl McpRequestHeaders {
    fn view(&self) -> McpHeaders<'_> {
        McpHeaders {
            method: self.method.iter().map(String::as_str).collect(),
            name: self.name.iter().map(String::as_str).collect(),
            protocol_version: self.version.iter().map(String::as_str).collect(),
        }
    }
}

/// Collect every `Mcp-Method`, `Mcp-Name` and `MCP-Protocol-Version` value.
/// All occurrences are kept so a duplicate is refused rather than one silently
/// picked.
///
/// A version that isn't UTF-8 is refused here, because the version decides
/// where the request is read from. An `Mcp-Method` or `Mcp-Name` that isn't
/// UTF-8 is only noted in `undecodable`: the caller refuses it when the
/// headers classify the request, and ignores it when the body does.
///
/// # Safety
/// `request` must be the valid pointer nginx passed to the access handler.
unsafe fn mcp_request_headers(
    request: *mut ngx_http_request_t,
) -> Result<McpRequestHeaders, McpDecision> {
    let req = unsafe { Request::from_ngx_http_request(request) };
    let (mut method, mut name, mut version) = (Vec::new(), Vec::new(), Vec::new());
    let mut undecodable = None;
    let mut encoded = false;
    let (mut content_types, mut json_utf8) = (0, true);
    for (k, v) in req.headers_in_iterator() {
        let Ok(k) = k.to_str() else { continue };
        if k.eq_ignore_ascii_case("content-encoding") {
            encoded |= !v
                .to_str()
                .is_ok_and(|v| v.trim().eq_ignore_ascii_case("identity"));
            continue;
        }
        if k.eq_ignore_ascii_case("content-type") {
            content_types += 1;
            json_utf8 &= v.to_str().is_ok_and(ngx_l402_core::mcp_json_content_type);
            continue;
        }
        let (slot, mirrored) = if k.eq_ignore_ascii_case("mcp-method") {
            (&mut method, Some("Mcp-Method"))
        } else if k.eq_ignore_ascii_case("mcp-name") {
            (&mut name, Some("Mcp-Name"))
        } else if k.eq_ignore_ascii_case("mcp-protocol-version") {
            (&mut version, None)
        } else {
            continue;
        };
        match (v.to_str(), mirrored) {
            (Ok(v), _) => slot.push(v.to_string()),
            (Err(_), Some(header)) => {
                if undecodable.is_none() {
                    undecodable = Some(header);
                }
            }
            (Err(_), None) => {
                return Err(McpDecision::Reject(
                    "MCP-Protocol-Version header is not valid UTF-8".to_string(),
                ))
            }
        }
    }
    Ok(McpRequestHeaders {
        method,
        name,
        version,
        undecodable,
        encoded,
        json_utf8: json_utf8 && content_types > 0,
    })
}

/// The request body of an older MCP client, once nginx has read it.
enum McpBody {
    /// nginx is still reading; the handler runs again when it is done.
    Pending,
    /// The whole body, from memory.
    Ready(Vec<u8>),
    /// nginx spooled the body to a temp file, as it does with one it won't
    /// hold in `client_body_buffer_size`.
    TooLarge,
    /// nginx won't read a body for this request (a subrequest, or a body
    /// already discarded).
    Unreadable,
    /// Reading failed; the status is nginx's.
    Failed(isize),
}

thread_local! {
    // The request whose body read `mcp_request_body` has on the stack, so a
    // synchronous callback that still finds no body can be told apart from
    // the first pass. Null outside that call.
    static MCP_BODY_READ: std::cell::Cell<*mut ngx_http_request_t> =
        const { std::cell::Cell::new(std::ptr::null_mut()) };
}

/// Runs when nginx has the whole body: resume the phases, which re-enters the
/// access handler with `request_body` set.
///
/// # Safety
/// Called by nginx with the valid request it was registered for.
unsafe extern "C" fn mcp_body_read(r: *mut ngx_http_request_t) {
    // SAFETY: `r` is the live request nginx read the body for.
    unsafe {
        (*r).write_event_handler = Some(ngx_http_core_run_phases);
        ngx_http_core_run_phases(r);
    }
}

/// Get the request body for the body classifier, asking nginx to read it on
/// the first call. The module reads nothing itself, so the read obeys
/// `client_max_body_size`, `client_body_timeout` and the rest as it would for
/// `proxy_pass`, which then reuses the same buffers.
///
/// # Safety
/// `r` must be the valid pointer nginx passed to the access handler.
unsafe fn mcp_request_body(r: *mut ngx_http_request_t) -> McpBody {
    // SAFETY: `r` is valid for the handler; `main` is always set.
    let req = unsafe { &mut *r };
    if req.request_body.is_null() {
        // For a subrequest, or a body already discarded, nginx skips the read
        // and calls the handler straight back with `request_body` still null,
        // which would re-enter forever. A null body while this request's own
        // read is on the stack is that case. (`discard_body()` can't tell:
        // nginx-sys misplaces the request bitfields, see `is_head`.)
        if r != req.main || MCP_BODY_READ.get() == r {
            return McpBody::Unreadable;
        }
        let outer = MCP_BODY_READ.replace(r);
        // SAFETY: a main request with no body read yet. nginx takes a
        // reference on the request for the read; `finalize(NGX_DONE)` gives
        // back the one the phase engine holds, as ngx_http_mirror_module does.
        // If the body is already buffered the callback has run by the time
        // this returns, and the request has been handled.
        let rc = unsafe { ngx_http_read_client_request_body(r, Some(mcp_body_read)) };
        MCP_BODY_READ.set(outer);
        if rc >= NGX_HTTP_SPECIAL_RESPONSE as ngx_int_t {
            return McpBody::Failed(rc);
        }
        unsafe { ngx_http_finalize_request(r, NGX_DONE as ngx_int_t) };
        return McpBody::Pending;
    }
    // SAFETY: checked non-null; nginx owns it for the request's lifetime.
    let rb = unsafe { &*req.request_body };
    if !rb.temp_file.is_null() {
        return McpBody::TooLarge;
    }
    let mut body = Vec::new();
    let mut link = rb.bufs;
    while !link.is_null() {
        // SAFETY: `bufs` is a null-terminated chain of nginx buffers; a
        // memory buffer's `pos..last` is the readable part.
        unsafe {
            let buf = (*link).buf;
            if !buf.is_null() {
                if (*buf).in_file() != 0 {
                    return McpBody::TooLarge;
                }
                let len = (*buf).last.offset_from((*buf).pos);
                if len > 0 {
                    body.extend_from_slice(std::slice::from_raw_parts((*buf).pos, len as usize));
                }
            }
            link = (*link).next;
        }
    }
    McpBody::Ready(body)
}

/// The 402 body for an MCP tool call: a JSON-RPC error whose `data` carries
/// what a client needs to pay — the price, the L402 challenge, and the NUT-24
/// request when Cashu is on.
fn mcp_payment_required_body(
    tool: &str,
    amount_msat: i64,
    www_authenticate: &str,
    cashu_request: Option<&str>,
    request_id: Option<&str>,
) -> String {
    use ngx_l402_core::escape_json;
    let mut data = format!(
        "{{\"tool\":\"{}\",\"amount_msat\":{},\"www_authenticate\":\"{}\"",
        escape_json(tool),
        amount_msat,
        escape_json(www_authenticate)
    );
    if let Some((macaroon, invoice)) = ngx_l402_core::parse_l402_header_value(www_authenticate) {
        data.push_str(&format!(
            ",\"macaroon\":\"{}\",\"invoice\":\"{}\"",
            escape_json(&macaroon),
            escape_json(&invoice)
        ));
    }
    if let Some(cashu) = cashu_request {
        data.push_str(&format!(",\"cashu\":\"{}\"", escape_json(cashu)));
    }
    data.push('}');
    let message = format!("Payment required to call {}", tool);
    match request_id {
        Some(id) => ngx_l402_core::jsonrpc_error_response(
            id,
            ngx_l402_core::MCP_PAYMENT_REQUIRED,
            &message,
            Some(&data),
        ),
        None => ngx_l402_core::jsonrpc_error_body(
            ngx_l402_core::MCP_PAYMENT_REQUIRED,
            &message,
            Some(&data),
        ),
    }
}

/// Read a payment header such as NUT-24's `X-Cashu` or BUD-07's `X-Lightning`,
/// if the client sent one.
///
/// Nginx only breaks out well-known headers as struct fields, so a custom one
/// has to be found by walking `headers_in`.
///
/// # Safety
/// `request` must be a valid, non-null request pointer for the duration of the
/// call, as guaranteed by Nginx for access-phase handlers.
unsafe fn payment_header(request: *mut ngx_http_request_t, name: &str) -> Option<String> {
    let req = unsafe { Request::from_ngx_http_request(request) };
    req.headers_in_iterator().find_map(|(header, value)| {
        header
            .to_str()
            .ok()
            .filter(|n| n.eq_ignore_ascii_case(name))
            .and_then(|_| value.to_str().ok())
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    })
}

/// A refused `X-Lightning` proof: the status to answer with and, for a 400,
/// its `X-Reason`.
type XLightningRefusal = (isize, Option<&'static str>);

/// Turn a BUD-07 `X-Lightning` proof into the L402 credential it stands for:
/// the macaroon stored when its invoice was issued, with its preimage.
fn redeem_x_lightning(proof: &str) -> Result<(String, [u8; 32]), XLightningRefusal> {
    let preimage = ngx_l402_core::parse_preimage(proof).ok_or((400, Some("invalid preimage")))?;
    // `l402_x_lightning` needs REDIS_URL, so a missing pool is an outage: ours,
    // not the payer's, and the payment stays good for a retry.
    let unavailable = |e: String| {
        error!("❌ Redis unavailable for an X-Lightning proof: {}", e);
        (503, None)
    };
    let pool = redis_pool().ok_or_else(|| unavailable("no pool".to_string()))?;
    let mut conn = pool.get().map_err(|e| unavailable(e.to_string()))?;
    match conn.get::<_, Option<String>>(ngx_l402_core::macaroon_record_key_for(&preimage)) {
        Ok(Some(macaroon)) => Ok((
            format!("L402 {}:{}", macaroon, hex::encode(preimage)),
            preimage,
        )),
        Ok(None) => Err((400, Some("unknown or expired invoice"))),
        Err(e) => Err(unavailable(e.to_string())),
    }
}

/// Offer a 402's invoice in BUD-07's `X-Lightning` header too, once its
/// macaroon is stored for the preimage to redeem. If it can't be stored the
/// header is left out: the invoice is still payable as L402, and no client is
/// sent a proof that can't be redeemed.
///
/// # Safety
/// `request` must be the valid request pointer nginx passed to the handler.
unsafe fn offer_x_lightning(
    request: *mut ngx_http_request_t,
    challenge: &str,
    macaroon_timeout: i64,
) {
    let Some((macaroon, invoice)) = ngx_l402_core::parse_l402_header_value(challenge) else {
        return;
    };
    let stored = extract_payment_hash_from_auth_str(&macaroon).and_then(|payment_hash| {
        let pool = redis_pool().ok_or("Redis unavailable")?;
        let mut conn = pool.get().map_err(|e| e.to_string())?;
        conn.set_ex::<_, _, ()>(
            ngx_l402_core::macaroon_record_key(&payment_hash),
            macaroon.as_str(),
            ngx_l402_core::macaroon_record_ttl(macaroon_timeout, get_preimage_ttl()),
        )
        .map_err(|e| e.to_string())
    });
    match stored {
        Ok(()) => {
            // SAFETY: guaranteed by the caller.
            let req = unsafe { Request::from_ngx_http_request(request) };
            req.add_header_out("X-Lightning", &invoice);
        }
        Err(e) => error!(
            "❌ X-Lightning not offered; its macaroon was not stored: {}",
            e
        ),
    }
}

/// # Safety
/// This function is an Nginx access-phase handler registered via
/// `postconfiguration`. Nginx guarantees that `request`, `request->connection`,
/// `request->connection->log`, and `request->loc_conf` are valid, non-null
/// pointers for the handler's lifetime.
pub unsafe extern "C" fn l402_access_handler_wrapper(request: *mut ngx_http_request_t) -> isize {
    let handler_start = Instant::now();

    // SAFETY: `request` is guaranteed non-null by Nginx for access-phase handlers.
    let r = unsafe { &mut *request };

    // SAFETY: `connection` and `log` are guaranteed valid by Nginx for the
    // lifetime of the request.
    let log = unsafe { &mut *(*r.connection).log };
    let log_ref = log as *mut ngx_log_s;

    // Check if L402 is enabled for this location
    let (
        auth_header,
        from_x_cashu,
        uri,
        method,
        amount_msat,
        macaroon_timeout,
        lnurl_addr,
        invoice_rate_limit,
        auto_detect_payment,
        dry_run,
        payment_html,
        indefinite_access,
        realm,
        log_format_json,
        mcp_charge,
        mcp_tools,
        mcp_upstream_validates,
        mcp_legacy,
        amount_msat_per_mib,
        size_url,
        content_length,
        x_lightning,
    ) = unsafe {
        // NOTE: `authorization` can be null — not every request carries the header.
        let authorization = if !r.headers_in.authorization.is_null() {
            // SAFETY: `authorization` checked non-null; Nginx guarantees
            // `value.data` is a valid C string for the header lifetime.
            Some(
                CStr::from_ptr((*r.headers_in.authorization).value.data as *const c_char)
                    .to_str()
                    .unwrap_or("")
                    .to_string(),
            )
        } else {
            None
        };
        // NUT-24 sends the token in `X-Cashu`, not in Authorization, so a
        // spec-compliant wallet retries the 402 with a header we would
        // otherwise ignore and challenge again forever. Fold it into the
        // same string the Cashu branch below already parses. An Authorization
        // of another scheme, such as a Blossom client's BUD-02 `Nostr` upload
        // auth, is for the upstream and must not hide the token.
        let (auth_header, from_x_cashu) = match authorization {
            Some(auth) if ngx_l402_core::is_payment_scheme(&auth) => (Some(auth), false),
            other => match payment_header(request, "x-cashu") {
                Some(token) => (Some(format!("Cashu {}", token)), true),
                None => (other, false),
            },
        };

        let uri = r.uri.to_string();
        let method = r.method as u32;

        // SAFETY: `loc_conf` is guaranteed valid by Nginx; `ctx_index` is set
        // during module registration and is within bounds.
        let loc_conf = r.loc_conf;
        // SAFETY: The config slot is allocated by `create_loc_conf` and merged
        // by Nginx before the access phase runs.
        let conf = &*((*loc_conf.add(ngx_http_l402_module.ctx_index)) as *const ModuleConfig);

        if !conf.enable.unwrap_or(false) {
            ngx_log_error!(NGX_LOG_INFO, log_ref, "L402 is disabled for this location");
            return NGX_DECLINED as isize;
        }

        // Methods the operator marked exempt (e.g. an informational `HEAD`) skip
        // the paywall entirely and pass through like a free location.
        if !conf.exempt_methods.is_empty() {
            let m = method_caveat_value(method);
            if conf.exempt_methods.iter().any(|em| em.as_str() == m) {
                ngx_log_error!(NGX_LOG_INFO, log_ref, "L402 exempt method; passing through");
                return NGX_DECLINED as isize;
            }
        }

        let amount_msat = conf.amount_msat;
        if amount_msat <= 0 {
            ngx_log_error!(
                NGX_LOG_INFO,
                log_ref,
                "L402 amount_msat is not set or invalid"
            );
            return 500;
        }

        let macaroon_timeout = conf.macaroon_timeout;
        if macaroon_timeout < 0 {
            ngx_log_error!(NGX_LOG_INFO, log_ref, "L402 macaroon_timeout is invalid");
            return 500;
        }

        let lnurl_addr = conf.lnurl_addr.clone();
        let invoice_rate_limit = conf.invoice_rate_limit;
        let auto_detect_payment = conf.auto_detect_payment.unwrap_or(false);
        let dry_run = conf.dry_run.unwrap_or(false);
        let payment_html = conf.payment_html.unwrap_or(true);
        let indefinite_access = conf.indefinite_access.unwrap_or(false);
        let realm = conf.realm.clone();
        let log_format_json = conf.log_format_json.unwrap_or(false);
        let mcp_charge = conf.mcp_charged_methods();
        let mcp_tools = conf.mcp_tools.clone();
        let mcp_upstream_validates = conf.mcp_upstream_validates.unwrap_or(false);
        let mcp_legacy = conf.mcp_legacy.unwrap_or(false);
        let amount_msat_per_mib = conf.amount_msat_per_mib;
        let size_url = conf
            .size_from
            .as_deref()
            .map(|base| ngx_l402_core::size_url(base, r.uri.as_bytes()));
        let content_length = r.headers_in.content_length_n;
        let x_lightning = conf.x_lightning.unwrap_or(false);

        (
            auth_header,
            from_x_cashu,
            uri.clone(),
            method,
            amount_msat,
            macaroon_timeout,
            lnurl_addr,
            invoice_rate_limit,
            auto_detect_payment,
            dry_run,
            payment_html,
            indefinite_access,
            realm,
            log_format_json,
            mcp_charge,
            mcp_tools,
            mcp_upstream_validates,
            mcp_legacy,
            amount_msat_per_mib,
            size_url,
            content_length,
            x_lightning,
        )
    };

    // SAFETY: `request` is the valid pointer nginx passed to this handler.
    let mcp_headers = mcp_charge
        .as_ref()
        .map(|_| unsafe { mcp_request_headers(request) });
    // With `l402_mcp_legacy on`, a client older than the mirrored headers is
    // classified from its body. Only the version header decides which it is.
    let mcp_from_body = mcp_legacy
        && matches!(&mcp_headers, Some(Ok(h))
            if ngx_l402_core::mcp_source(&h.view()) == Ok(McpSource::Body));
    // Those clients also hold a session: a `GET` opens its event stream and a
    // `DELETE` ends it. Neither carries a call, so both pass, but only with an
    // empty body: an upstream that parses the body whatever the method would
    // otherwise run a call in one for free. The body is read rather than
    // judged from `Content-Length` and `Transfer-Encoding`, because an HTTP/2
    // or HTTP/3 request can carry one with neither.
    if mcp_from_body && (method == NGX_HTTP_GET || method == NGX_HTTP_DELETE) {
        // SAFETY: `request` is the valid pointer nginx passed to this handler.
        let empty = match unsafe { mcp_request_body(request) } {
            McpBody::Pending => return NGX_DONE as isize,
            McpBody::Failed(rc) => return rc,
            McpBody::Ready(body) => body.is_empty(),
            McpBody::TooLarge | McpBody::Unreadable => false,
        };
        if empty {
            ngx_log_error!(
                NGX_LOG_INFO,
                log_ref,
                "L402 MCP session {} from an older client; passing through",
                method_caveat_value(method)
            );
            return NGX_DECLINED as isize;
        }
        ngx_log_error!(
            NGX_LOG_INFO,
            log_ref,
            "L402 MCP request rejected: {} from an older client carries a body",
            method_caveat_value(method)
        );
        // Shadow mode never blocks.
        if dry_run {
            return NGX_DECLINED as isize;
        }
        let body = ngx_l402_core::jsonrpc_error_body(
            ngx_l402_core::JSONRPC_INVALID_REQUEST,
            "Invalid request: a GET or DELETE carries no body",
            None,
        );
        // SAFETY: `request` is the valid pointer nginx passed to this handler.
        return unsafe { send_json_response(request, 400, body) };
    }

    // 2026-07-28 removed the GET stream and the DELETE that ended a session,
    // and tells a server to answer both with `405`. Only `POST` carries the
    // mirrored headers, so nothing else is classified or let through. Methods
    // in `l402_exempt_methods` (a CORS `OPTIONS`, say) have already returned.
    if mcp_charge.is_some() && method != NGX_HTTP_POST {
        ngx_log_error!(
            NGX_LOG_INFO,
            log_ref,
            "L402 MCP endpoint takes POST only; got {}",
            method_caveat_value(method)
        );
        // Shadow mode never blocks.
        if dry_run {
            return NGX_DECLINED as isize;
        }
        // SAFETY: `request` is the valid pointer nginx passed to this handler.
        let req = unsafe { Request::from_ngx_http_request(request) };
        let _ = req.add_header_out("Allow", "POST");
        // SAFETY: as above.
        return unsafe {
            send_response(
                request,
                405,
                "MCP endpoints take POST only\n".to_string(),
                "text/plain; charset=utf-8",
            )
        };
    }

    // The body of an older client's `POST`. nginx may still be reading it: the
    // handler then returns and runs again from the top once it is all here.
    if mcp_from_body && matches!(&mcp_headers, Some(Ok(h)) if h.encoded) {
        ngx_log_error!(
            NGX_LOG_INFO,
            log_ref,
            "L402 MCP request rejected: an older client's body has a Content-Encoding other than identity"
        );
        // Shadow mode never blocks.
        if dry_run {
            return NGX_DECLINED as isize;
        }
        // RFC 9110 answers a content coding the server won't take with `415`.
        let body = ngx_l402_core::jsonrpc_error_body(
            ngx_l402_core::JSONRPC_INVALID_REQUEST,
            "Invalid request: the body must not be content-encoded",
            None,
        );
        // SAFETY: `request` is the valid pointer nginx passed to this handler.
        return unsafe { send_json_response(request, 415, body) };
    }
    if mcp_from_body && matches!(&mcp_headers, Some(Ok(h)) if !h.json_utf8) {
        ngx_log_error!(
            NGX_LOG_INFO,
            log_ref,
            "L402 MCP request rejected: an older client's body is not declared as application/json in UTF-8"
        );
        // Shadow mode never blocks.
        if dry_run {
            return NGX_DECLINED as isize;
        }
        let body = ngx_l402_core::jsonrpc_error_body(
            ngx_l402_core::JSONRPC_INVALID_REQUEST,
            "Invalid request: the body must be sent as application/json in UTF-8",
            None,
        );
        // SAFETY: `request` is the valid pointer nginx passed to this handler.
        return unsafe { send_json_response(request, 415, body) };
    }
    let mcp_body = if mcp_from_body {
        // SAFETY: `request` is the valid pointer nginx passed to this handler.
        match unsafe { mcp_request_body(request) } {
            McpBody::Pending => return NGX_DONE as isize,
            McpBody::Failed(rc) => return rc,
            McpBody::Ready(body) => Some(body),
            unread @ (McpBody::TooLarge | McpBody::Unreadable) => {
                let too_large = matches!(unread, McpBody::TooLarge);
                ngx_log_error!(
                    NGX_LOG_ERR,
                    log_ref,
                    "L402 MCP request body can't be classified: {}",
                    if too_large {
                        "nginx spooled it to disk; raise client_body_buffer_size for this location"
                    } else {
                        "nginx reads no body for a subrequest or a discarded body"
                    }
                );
                // Shadow mode never blocks.
                if dry_run {
                    return NGX_DECLINED as isize;
                }
                let (status, message) = if too_large {
                    (413, "Invalid request: the body is too large to classify")
                } else {
                    (400, "Invalid request: the body can't be read")
                };
                let body = ngx_l402_core::jsonrpc_error_body(
                    ngx_l402_core::JSONRPC_INVALID_REQUEST,
                    message,
                    None,
                );
                // SAFETY: `request` is the valid pointer nginx passed to this handler.
                return unsafe { send_json_response(request, status, body) };
            }
        }
    } else {
        None
    };

    // An MCP endpoint takes every call as `POST` to one URL, so the tool comes
    // from the mirrored `Mcp-Name` header, or from the body for an older
    // client. Discovery and tools listed `free` pass; a request neither can
    // vouch for is refused rather than priced.
    let mut mcp_method: Option<String> = None;
    // The JSON-RPC `id` of an older client's request, to answer it by.
    let mut mcp_request_id: Option<String> = None;
    let mcp_decision = match (&mcp_charge, mcp_headers) {
        (Some(charge), Some(Ok(headers))) => Some(match &mcp_body {
            Some(body) => {
                let (decision, id) = ngx_l402_core::classify_mcp_body(body, charge, &mcp_tools);
                mcp_request_id = id;
                decision
            }
            None => match headers.undecodable {
                Some(header) => McpDecision::Reject(format!("{header} header is not valid UTF-8")),
                None => ngx_l402_core::classify_mcp_request(
                    &headers.view(),
                    charge,
                    &mcp_tools,
                    mcp_upstream_validates,
                ),
            },
        }),
        (Some(_), Some(Err(refused))) => Some(refused),
        _ => None,
    };
    let mcp_tool: Option<String> = match mcp_decision {
        None => None,
        Some(decision) => match decision {
            McpDecision::Free => return NGX_DECLINED as isize,
            McpDecision::Charged { method, name } => {
                mcp_method = Some(method);
                Some(name)
            }
            // A header problem (`-32020`), an unsupported protocol version
            // (`-32022`) or a body that can't be classified; each is a `400`
            // with a JSON-RPC body.
            refused @ (McpDecision::Reject(_)
            | McpDecision::UnsupportedVersion { .. }
            | McpDecision::BadBody { .. }) => {
                let reason = refused.reject_reason().unwrap_or_default();
                ngx_log_error!(
                    NGX_LOG_INFO,
                    log_ref,
                    "L402 MCP request rejected: {}",
                    reason
                );
                if log_format_json {
                    log_json_event(
                        "l402_mcp_rejected",
                        &uri,
                        backend_label(),
                        &format!(
                            ",\"client_ip\":\"{}\",\"reason\":\"{}\",\"dry_run\":{}",
                            ngx_l402_core::escape_json(&get_client_ip(request)),
                            ngx_l402_core::escape_json(&reason),
                            dry_run
                        ),
                    );
                }
                // Shadow mode never blocks, rejections included.
                if dry_run {
                    return NGX_DECLINED as isize;
                }
                let body = refused.reject_body().unwrap_or_default();
                // SAFETY: `request` is the valid pointer nginx passed to this handler.
                return unsafe { send_json_response(request, 400, body) };
            }
        },
    };
    // The tool's own `l402_mcp_tool` price, when it has one. A `free` tool
    // never gets here: the classifier passed it above.
    let mcp_static_price = mcp_tool
        .as_ref()
        .and_then(|name| mcp_tools.iter().find(|(n, _)| n == name))
        .and_then(|(_, price)| match price {
            McpToolPrice::Msat(msat) => Some(*msat),
            McpToolPrice::Free => None,
        });

    // Bind the macaroon to the exact request URI and HTTP method so a
    // token paid for `GET /v1/data` can't be replayed against `POST /v1/data`.
    // NOTE: no path normalization — stripping .html / trailing-slash suffixes
    // would widen the macaroon scope to the parent directory, allowing a token
    // issued for /docs/page.html to be reused against /docs/secret.
    // In realm mode the binding is `Realm = <name>` (one payment covers the whole
    // location); otherwise it's the exact path. Method is bound either way.
    let request_path = uri.clone();
    let request_method = method_caveat_value(method);
    // One binding drives mint, verify, and the dry-run log — so they can't drift.
    let binding = request_binding(realm.as_deref(), &request_path, request_method);
    // An MCP token also names its tool and MCP method, so one bought for a
    // cheap tool can't call an expensive one on the same endpoint, and one
    // bought for `tools/call` can't open `prompts/get` of the same name.
    let binding = match (&mcp_tool, &mcp_method) {
        (Some(name), Some(m)) => match binding
            .with_bound(MCP_TOOL_CAVEAT, name.as_str())
            .and_then(|b| b.with_bound(MCP_METHOD_CAVEAT, m.as_str()))
        {
            Some(b) => b,
            None => {
                error!("Failed to bind the token to MCP tool; returning 500");
                return 500;
            }
        },
        _ => binding,
    };
    let mut caveats = binding.to_caveats();

    let module = match MODULE.get() {
        Some(m) => m,
        None => {
            error!("Module not initialized — returning 500");
            return 500;
        }
    };

    // BUD-07: a client whose Authorization belongs to the upstream, such as a
    // Blossom upload's BUD-02 auth, pays the 402's invoice and proves it with
    // the bare preimage in `X-Lightning`. The macaroon stored with that invoice
    // says what was paid for, so the proof is checked as the L402 credential
    // `<macaroon>:<preimage>`, and refused as BUD-07 asks: 400 with `X-Reason`.
    let mut auth_header = auth_header;
    let mut x_lightning_preimage = None;
    let mut x_lightning_refusal = None;
    if x_lightning
        && !auth_header
            .as_deref()
            .is_some_and(ngx_l402_core::is_payment_scheme)
    {
        // SAFETY: `request` is the valid pointer nginx passed to this handler.
        if let Some(proof) = unsafe { payment_header(request, "x-lightning") } {
            match redeem_x_lightning(&proof) {
                Ok((credential, preimage)) => {
                    auth_header = Some(credential);
                    x_lightning_preimage = Some(preimage);
                }
                Err(refusal) => x_lightning_refusal = Some(refusal),
            }
        }
    }

    // Fetch dynamic config (price + lnurl) from Redis only when it can affect the
    // outcome: the Cashu auth path needs the per-path amount + lnurl for verification,
    // and every path that ends in a 402 challenge needs them to quote the price. An
    // L402 macaroon is checked without either, so its Redis round-trip waits until
    // the check ends in a 402 (an auto-detect retry whose invoice is unpaid).
    //
    // Except where one token meets more than one price: a realm, or a price by
    // size. There the token records what it paid and is checked against this
    // request's price, so the price comes first.
    //
    // A refused X-Lightning proof ends in a 400 or 503, which quotes no price.
    let amount_bound = realm.is_some() || amount_msat_per_mib.is_some();
    let needs_dynamic_config = x_lightning_refusal.is_none()
        && (amount_bound
            || match auth_header.as_deref() {
                Some(s) => !ngx_l402_core::is_l402_scheme(s),
                None => true,
            });

    let resolve_price = || -> (i64, Option<String>, &'static str) {
        let redis_start = Instant::now();
        let tool_key = mcp_tool
            .as_deref()
            .map(|name| ngx_l402_core::mcp_tool_price_key(&request_path, name));
        let (dynamic_amount, dynamic_lnurl, dynamic_tool_amount) =
            module.get_dynamic_config(&request_path, tool_key.as_deref());
        if perf_log_enabled() {
            debug!(
                "perf: stage=redis_dynamic_config duration_us={} path={}",
                redis_start.elapsed().as_micros(),
                request_path
            );
        }
        // Most specific first: the tool's Redis price, its `l402_mcp_tool`
        // line, then the location's Redis price and default.
        let (amount, src) = if dynamic_tool_amount > 0 {
            (dynamic_tool_amount, "dynamic")
        } else if let Some(price) = mcp_static_price {
            (price, "static")
        } else if dynamic_amount > 0 {
            (dynamic_amount, "dynamic")
        } else {
            (amount_msat, "static")
        };
        (amount, dynamic_lnurl.or_else(|| lnurl_addr.clone()), src)
    };

    let (mut final_amount, mut final_lnurl_addr, mut price_source) = if needs_dynamic_config {
        resolve_price()
    } else {
        // Not read by the L402 macaroon check; replaced below if it ends in a
        // challenge.
        (
            mcp_static_price.unwrap_or(amount_msat),
            lnurl_addr.clone(),
            "static",
        )
    };

    // The price found so far is the floor. A refused X-Lightning proof is
    // answered without a price, so it isn't sized.
    if let (Some(rate), None) = (amount_msat_per_mib, x_lightning_refusal) {
        match request_bytes(size_url.as_deref(), content_length) {
            Ok(bytes) => {
                let priced = ngx_l402_core::size_price_msat(bytes, rate, final_amount);
                if priced > final_amount {
                    (final_amount, price_source) = (priced, "size");
                }
            }
            Err(status) => {
                ngx_log_error!(
                    NGX_LOG_INFO,
                    log_ref,
                    "L402 request can't be priced by size; answering {}",
                    status
                );
                // Shadow mode never blocks.
                if dry_run {
                    return NGX_DECLINED as isize;
                }
                return status;
            }
        }
    }
    if amount_bound {
        caveats.push(ngx_l402_core::amount_caveat(final_amount));
    }

    metrics::inc(metrics::Metric::RequestsTotal);
    let auth_present = auth_header.is_some() || x_lightning_refusal.is_some();
    let auth_start = Instant::now();
    let result = match x_lightning_refusal {
        Some((status, _)) => status,
        None => l402_access_handler(
            auth_header,
            uri,
            method,
            final_amount,
            &binding,
            final_lnurl_addr.clone(),
            auto_detect_payment,
            indefinite_access,
            macaroon_timeout,
            amount_bound.then_some(amount_msat),
        ),
    };
    // The replacement challenge must quote what a fresh one would: the Redis
    // tool or path price and the Redis LNURL, not the static fallback.
    if !needs_dynamic_config && result == 402 {
        (final_amount, final_lnurl_addr, price_source) = resolve_price();
    }
    // An X-Lightning proof the L402 check turned down was either spent already
    // or bought for another request; the client is told which.
    let x_reason = match (x_lightning_refusal, x_lightning_preimage) {
        (Some((_, reason)), _) => reason,
        (None, Some(preimage)) if result == 401 => {
            Some(if !indefinite_access && is_preimage_used(&preimage) {
                "payment already used"
            } else {
                "payment not valid for this request"
            })
        }
        // A refused X-Cashu token is a failed BUD-07 proof too, 400 even where
        // the Cashu check said 401. Our own failure has no reason.
        _ if from_x_cashu => LAST_CASHU_REASON.with(|r| r.take()),
        _ => None,
    };
    let result = if x_reason.is_some() { 400 } else { result };
    let auth_duration = auth_start.elapsed();

    if perf_log_enabled() {
        debug!(
            "perf: stage=auth_check duration_us={} path={}",
            auth_duration.as_micros(),
            request_path
        );
    }

    if dry_run {
        return handle_dry_run_passthrough(
            request,
            log_ref,
            module,
            &request_path,
            final_amount,
            price_source,
            final_lnurl_addr,
            macaroon_timeout,
            caveats,
            result,
            auth_present,
            invoice_rate_limit,
        );
    }

    // Enforce-mode outcome counters. Deliberately skipped above for dry-run
    // so shadow traffic doesn't pollute enforce-mode SLO dashboards. The
    // per-method counters are consumed from the thread-local set by
    // `l402_access_handler` so the invariant `valid = lightning + cashu`
    // holds and shadow traffic never ticks them.
    match result {
        r if r == NGX_DECLINED as isize => {
            metrics::inc(metrics::Metric::PaymentsValidTotal);
            let payment_method = LAST_PAYMENT_METHOD.with(|m| m.take());
            match payment_method {
                Some(PaymentMethod::Lightning) => {
                    metrics::inc(metrics::Metric::PaymentsLightningTotal)
                }
                Some(PaymentMethod::Cashu) => metrics::inc(metrics::Metric::PaymentsCashuTotal),
                None => {}
            }
            if log_format_json {
                let method_field = match payment_method {
                    Some(PaymentMethod::Lightning) => ",\"method\":\"lightning\"",
                    Some(PaymentMethod::Cashu) => ",\"method\":\"cashu\"",
                    None => "",
                };
                log_json_event(
                    "l402_verify",
                    &request_path,
                    backend_label(),
                    &format!(
                        ",\"client_ip\":\"{}\",\"auth_state\":\"valid\"{},\"latency_ms\":{}",
                        ngx_l402_core::escape_json(&get_client_ip(request)),
                        method_field,
                        auth_duration.as_millis()
                    ),
                );
            }
        }
        // 400 joins 401: a Cashu token rejected under NUT-24 is an invalid
        // payment, same as a bad preimage. 500 stays out — that is our failure,
        // not the payer's, and must not inflate the invalid-payment count.
        400 | 401 => {
            metrics::inc(metrics::Metric::PaymentsInvalidTotal);
            if log_format_json {
                log_json_event(
                    "l402_verify",
                    &request_path,
                    backend_label(),
                    &format!(
                        ",\"client_ip\":\"{}\",\"auth_state\":\"invalid\",\"latency_ms\":{}",
                        ngx_l402_core::escape_json(&get_client_ip(request)),
                        auth_duration.as_millis()
                    ),
                );
            }
        }
        402 => metrics::inc(metrics::Metric::PaymentsMissingTotal),
        _ => {}
    }

    // RFC 9110 requires a 401 to carry a challenge, and a 401 without one —
    // bad macaroon, bad preimage, replay — leaves clients with no stated way
    // forward. Naming the scheme is a valid challenge and costs nothing;
    // minting a fresh invoice for each failed credential is the expense
    // `l402_invoice_rate_limit` exists to bound, so the client is told to
    // retry unauthenticated for a full 402 challenge instead.
    if result == 401 {
        // SAFETY: `request` is non-null and valid for this handler's lifetime,
        // as guaranteed by nginx before invoking the handler.
        unsafe {
            let req = Request::from_ngx_http_request(request);
            req.add_header_out("WWW-Authenticate", "L402");
        }
    }
    if let Some(reason) = x_reason {
        ngx_log_error!(
            NGX_LOG_INFO,
            log_ref,
            "L402 payment proof refused: {}",
            reason
        );
        // SAFETY: as above.
        unsafe {
            let req = Request::from_ngx_http_request(request);
            req.add_header_out("X-Reason", reason);
        }
    }

    // Only set L402 header if result is 402
    if result == 402 {
        if let Some((max_requests, window_secs)) = invoice_rate_limit {
            let client_ip = get_client_ip(request);
            // SAFETY: `request` is the valid pointer nginx passed to this handler.
            let within_limit = unsafe {
                warn_if_proxy_header_ignored(request, &client_ip);
                check_invoice_rate_limit(request, &client_ip, max_requests, window_secs)
            };
            if !within_limit {
                metrics::inc(metrics::Metric::RateLimitedTotal);
                ngx_log_error!(
                    NGX_LOG_WARN,
                    log_ref,
                    "Invoice rate limit exceeded for IP={}",
                    client_ip
                );
                if log_format_json {
                    log_json_event(
                        "l402_rate_limited",
                        &request_path,
                        backend_label(),
                        &format!(
                            ",\"client_ip\":\"{}\",\"window_secs\":{}",
                            ngx_l402_core::escape_json(&client_ip),
                            window_secs
                        ),
                    );
                }
                // SAFETY: `request` is non-null and valid for this handler's
                // lifetime, as guaranteed by nginx before invoking the handler.
                unsafe {
                    let req = Request::from_ngx_http_request(request);
                    req.add_header_out("Retry-After", &window_secs.to_string());
                }
                return 429;
            }
        }
        // Only count as "issued" once we're past the rate-limit gate.
        metrics::inc(metrics::Metric::ChallengesIssuedTotal);

        let rt = get_handler_runtime();

        // Check if Cashu is enabled and P2PK mode is active
        // Use initialized state instead of reading env vars (workers don't have access to env)
        let cashu_ecash_support = cashu::is_cashu_ecash_enabled();
        let p2pk_mode = cashu::is_p2pk_mode_enabled();

        ngx_log_error!(
            NGX_LOG_INFO,
            log_ref,
            "cashu_ecash_support={} p2pk_mode={}",
            cashu_ecash_support,
            p2pk_mode
        );

        // Advertise the NUT-24 challenge whenever Cashu is accepted, not only in
        // P2PK mode. The request differs between the two — P2PK adds a `nut10`
        // lock — but a standard-mode gateway still has to state the amount, unit
        // and mints, or a NUT-24 wallet cannot construct a payable token.
        if cashu_ecash_support {
            ngx_log_error!(
                NGX_LOG_INFO,
                log_ref,
                "Generating X-Cashu header (NUT-24, p2pk={})",
                p2pk_mode
            );

            if let Some(cashu_payment_request) = module.get_cashu_payment_request(final_amount) {
                unsafe {
                    let req = Request::from_ngx_http_request(request);
                    req.add_header_out("X-Cashu", &cashu_payment_request);
                    ngx_log_error!(
                        NGX_LOG_INFO,
                        log_ref,
                        "✅ Set X-Cashu header: {}",
                        &cashu_payment_request[..50.min(cashu_payment_request.len())]
                    );
                }
            } else {
                ngx_log_error!(
                    NGX_LOG_ERR,
                    log_ref,
                    "❌ Failed to generate X-Cashu payment request"
                );
            }
        } else {
            ngx_log_error!(
                NGX_LOG_INFO,
                log_ref,
                "X-Cashu header not sent (cashu={})",
                cashu_ecash_support
            );
        }

        // Always send L402 header as well (for Lightning payments)
        // Pass lnurl_addr for per-location LNURL-based invoice generation
        let invoice_start = Instant::now();
        // Caveats for the 402 challenge come from the same binding, so the
        // minted token matches what verification will expect (realm-aware),
        // plus the price paid where the token is checked against one.
        let challenge_caveats = caveats;
        // Defense in depth: a panic from the LNURL library unwinding
        // through nginx's C stack is UB in a cdylib and crashes the worker.
        // 2.3.4 propagates errors instead of panicking, but the dependency
        // boundary isn't ours to trust, so the guard stays.
        // Backends bound connecting, not the call, so an unanswered request
        // would hold this worker until the client gave up. Generous because a
        // worker's first request builds its own channel: this catches a request
        // that will never finish, it is not a latency budget.
        const CHALLENGE_TIMEOUT: Duration = Duration::from_secs(25);
        // Remember *why* challenge synthesis failed so the JSON event can
        // carry an error type instead of a free-form message.
        let mut challenge_error_kind: Option<&'static str> = None;
        let header_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            rt.block_on(async {
                tokio::time::timeout(
                    CHALLENGE_TIMEOUT,
                    module.get_l402_header(
                        challenge_caveats,
                        final_amount,
                        macaroon_timeout,
                        final_lnurl_addr.clone(),
                    ),
                )
                .await
            })
        }))
        .unwrap_or_else(|_| {
            challenge_error_kind = Some("panic");
            error!("❌ Panic in get_l402_header (LNURL resolution failure); returning 500");
            Ok(None)
        })
        .unwrap_or_else(|_| {
            challenge_error_kind = Some("timeout");
            error!(
                "❌ Invoice generation timed out after {}s",
                CHALLENGE_TIMEOUT.as_secs()
            );
            None
        });

        if perf_log_enabled() {
            debug!(
                "perf: stage=invoice_generation duration_us={} path={}",
                invoice_start.elapsed().as_micros(),
                request_path
            );
        }

        match header_result {
            Some(header_value) => {
                metrics::inc(metrics::Metric::InvoicesGeneratedTotal);
                if log_format_json {
                    log_json_event(
                        "l402_challenge",
                        &request_path,
                        backend_label(),
                        &format!(
                            ",\"client_ip\":\"{}\",\"auth_state\":\"missing\",\"price_msat\":{},\"price_source\":\"{}\",\"latency_ms\":{}{}",
                            ngx_l402_core::escape_json(&get_client_ip(request)),
                            final_amount,
                            price_source,
                            invoice_start.elapsed().as_millis(),
                            mcp_tool
                                .as_deref()
                                .map(|t| format!(
                                    ",\"mcp_tool\":\"{}\"",
                                    ngx_l402_core::escape_json(t)
                                ))
                                .unwrap_or_default()
                        ),
                    );
                }

                // Set WWW-Authenticate header for API clients
                unsafe {
                    ngx_log_error!(
                        NGX_LOG_INFO,
                        log_ref,
                        "Setting L402/WWW-Authenticate header"
                    );
                    let req = Request::from_ngx_http_request(request);
                    req.add_header_out("WWW-Authenticate", &header_value);
                }
                // BUD-07 clients pay the same invoice from `X-Lightning`. Not
                // on a HEAD 402: its macaroon is bound to HEAD, so the preimage
                // would be refused on the GET or PUT a client sends it with.
                if x_lightning && method != NGX_HTTP_HEAD {
                    // SAFETY: `request` is the valid pointer nginx passed to this handler.
                    unsafe { offer_x_lightning(request, &header_value, macaroon_timeout) };
                }

                // Render and send the HTML payment page for browser clients.
                // API clients that check WWW-Authenticate will still function
                // correctly because the header is already set above.
                //
                // An MCP client gets the challenge as a JSON-RPC error it can
                // read, alongside the same `WWW-Authenticate` header existing
                // L402 clients use.
                if let Some(name) = &mcp_tool {
                    let cashu_pr = if cashu_ecash_support {
                        module.get_cashu_payment_request(final_amount)
                    } else {
                        None
                    };
                    let body = mcp_payment_required_body(
                        name,
                        final_amount,
                        &header_value,
                        cashu_pr.as_deref(),
                        mcp_request_id.as_deref(),
                    );
                    // An older client reads a `402` as a broken transport, and
                    // some drop the whole session on it. Its request has an
                    // `id`, so the challenge goes back as the JSON-RPC error
                    // response to that request, which every client can read.
                    let status = if mcp_request_id.is_some() { 200 } else { 402 };
                    // SAFETY: `request` is the valid pointer nginx passed to this handler.
                    return unsafe { send_json_response(request, status, body) };
                }

                // `l402_payment_html off` stops here: the challenge headers are
                // already attached, and an API client or agent only discards the
                // page.
                if !payment_html {
                    // SAFETY: `request` is the valid pointer nginx passed to this handler.
                    return unsafe { send_empty_response(request, 402) };
                }
                if let Some((macaroon_b64, invoice)) =
                    ngx_l402_core::parse_l402_header_value(&header_value)
                {
                    // Show the Cashu tab whenever cashu ecash support is enabled.
                    // P2PK mode controls only the X-Cashu payment request header.
                    let cashu_en = cashu_ecash_support;
                    // Retrieve the Cashu payment request that was generated
                    // earlier (if any) — re-use module ref already in scope.
                    let cashu_pr_owned: Option<String> = if cashu_en {
                        module.get_cashu_payment_request(final_amount)
                    } else {
                        None
                    };
                    let cashu_mint_list: Vec<String> = if cashu_en {
                        cashu::get_whitelisted_mints()
                            .map(|m| {
                                // Sorted: HashSet iteration order is not stable,
                                // so the list would otherwise reshuffle per request.
                                let mut v: Vec<String> = m.iter().cloned().collect();
                                v.sort();
                                v
                            })
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    let html = ngx_l402_core::render_payment_page(
                        &invoice,
                        final_amount,
                        &macaroon_b64,
                        auto_detect_payment,
                        cashu_en,
                        cashu_pr_owned.as_deref(),
                        &cashu_mint_list,
                    );
                    return unsafe { send_html_response(request, 402, html) };
                }
                // Fallback: could not parse header, return plain 402
            }
            None => {
                metrics::inc(metrics::Metric::InvoicesGenerationErrorsTotal);
                ngx_log_error!(NGX_LOG_ERR, log_ref, "Failed to get L402 header");
                if log_format_json {
                    log_json_event(
                        "l402_challenge_error",
                        &request_path,
                        backend_label(),
                        &format!(
                            ",\"client_ip\":\"{}\",\"error\":\"{}\",\"latency_ms\":{}",
                            ngx_l402_core::escape_json(&get_client_ip(request)),
                            challenge_error_kind.unwrap_or("backend"),
                            invoice_start.elapsed().as_millis()
                        ),
                    );
                }
                return 500;
            }
        }
    }

    if perf_log_enabled() {
        debug!(
            "perf: stage=total duration_us={} path={} result={}",
            handler_start.elapsed().as_micros(),
            request_path,
            result
        );
    }

    result
}

// Thin entry point the C wrapper forwards to; packing its 8 parameters into
// a struct is intentionally deferred to keep the FFI call site simple.
#[allow(clippy::too_many_arguments)]
pub fn l402_access_handler(
    auth_header: Option<String>,
    uri: String,
    method: u32,
    amount_msat: i64,
    binding: &RequestBinding,
    lnurl_addr: Option<String>,
    auto_detect_payment: bool,
    indefinite_access: bool,
    // Macaroon lifetime in seconds (0 = never expires). Sizes the preimage
    // replay marker so it always outlives the token it protects.
    macaroon_timeout: i64,
    // Set where a token must have paid at least `amount_msat`: the price a
    // token without an `AmountMsat` caveat is taken to have paid.
    unbound_msat: Option<i64>,
) -> isize {
    // Reset so the wrapper never reads a stale method or reason from a prior
    // request.
    LAST_PAYMENT_METHOD.with(|m| m.set(None));
    LAST_CASHU_REASON.with(|r| r.set(None));

    let module = match MODULE.get() {
        Some(m) => m,
        None => {
            error!("Module not initialized — returning 500");
            return 500;
        }
    };

    debug!(
        "🔍 Processing request - Method: {:?}, URI: {:?}",
        method, uri
    );

    if let Some(auth_str) = auth_header {
        // NOTE: never log the raw Authorization header — it contains the
        // macaroon and the one-time-use preimage, which are replayable
        // payment credentials. Log only that a header was present.
        debug!("🔑 Found authorization header (len={})", auth_str.len());

        if auth_str.starts_with("Cashu ") {
            let token = auth_str.trim_start_matches("Cashu ").trim().to_string();

            let rt = get_handler_runtime();

            // A panic must not unwind across the FFI boundary — undefined
            // behaviour in a cdylib. Same guard the LNURL invoice path uses.
            let verify_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                rt.block_on(async {
                    module
                        .verify_cashu_token(&token, amount_msat, lnurl_addr.clone())
                        .await
                })
            }));

            match verify_result {
                Ok(Ok(())) => {
                    LAST_PAYMENT_METHOD.with(|m| m.set(Some(PaymentMethod::Cashu)));
                    return NGX_DECLINED as isize;
                }
                Ok(Err(e)) => {
                    let status = e.http_status();
                    error!("❌ Error verifying Cashu token ({}): {}", status, e);
                    LAST_CASHU_REASON.with(|r| r.set(e.reason()));
                    return status;
                }
                Err(_) => {
                    error!("❌ Panic while verifying Cashu token; returning 500");
                    return 500;
                }
            }
        } else if ngx_l402_core::is_l402_scheme(&auth_str) {
            // ── Determine whether the header has a preimage suffix ──────────
            // Classic:     L402 <macaroon>:<hex-preimage>
            // Auto-detect: L402 <macaroon>           (no colon / preimage)
            let token = auth_str.trim().trim_start_matches("L402 ");
            let has_preimage = token.contains(':');

            // ── Try the auto-detect path first when enabled ─────────────────
            if auto_detect_payment && !has_preimage {
                info!("🔍 Auto-detect path: no preimage in header, querying node");

                // 1. Extract payment_hash from macaroon identifier
                let payment_hash = match extract_payment_hash_from_auth_str(&auth_str) {
                    Ok(h) => h,
                    Err(e) => {
                        warn!("⚠️ Failed to extract payment_hash from macaroon: {}", e);
                        return 401;
                    }
                };

                // 2. Deserialise macaroon for verification later
                let mac = match utils::get_macaroon_from_string(token.to_string()) {
                    Ok(m) => m,
                    Err(e) => {
                        warn!("⚠️ Failed to deserialise macaroon: {}", e);
                        return 401;
                    }
                };

                // 3. Check everything but the payment first, so only a token
                // issued here for this request can cost a node lookup.
                let issued = binding.check_bound(&mac).and_then(|()| {
                    let key = macaroon::MacaroonKey::generate(&module.root_key);
                    binding
                        .verifier()
                        .verify(&mac, &key, Vec::new())
                        .map_err(|e| e.to_string())
                });
                if let Err(e) = issued {
                    warn!("⚠️ L402 auto-detect verification failed: {}", e);
                    return 401;
                }

                // 4. Resolve preimage: Redis cache → node lookup
                let preimage_bytes: Vec<u8> =
                    if let Some(cached) = get_cached_settled_preimage(&payment_hash) {
                        debug!("💾 Using cached settled preimage");
                        cached
                    } else if is_known_unpaid(&payment_hash) {
                        info!("⏳ Invoice not yet settled — returning 402");
                        return 402;
                    } else {
                        // Reuse the per-worker LN client + handler runtime (same as
                        // invoice generation) — no separate detector or runtime.
                        let rt = get_handler_runtime();
                        const AUTODETECT_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
                        match rt.block_on(async {
                            tokio::time::timeout(
                                AUTODETECT_LOOKUP_TIMEOUT,
                                module.lookup_invoice(payment_hash.to_vec()),
                            )
                            .await
                        }) {
                            Ok(Ok(Some(p))) => {
                                // Cache for future requests
                                if let Err(e) = cache_settled_preimage(&payment_hash, &p) {
                                    warn!("⚠️ Failed to cache settled preimage: {}", e);
                                }
                                p
                            }
                            Ok(Ok(None)) => {
                                info!("⏳ Invoice not yet settled — returning 402");
                                return 402;
                            }
                            Ok(Err(e)) => {
                                error!("❌ Node invoice lookup failed: {}", e);
                                return 500;
                            }
                            Err(_) => {
                                // A timeout means settlement is unknown, not
                                // that it did not happen.
                                error!(
                                    "Invoice lookup timed out after {}s",
                                    AUTODETECT_LOOKUP_TIMEOUT.as_secs()
                                );
                                return 500;
                            }
                        }
                    };

                // 5. Check replay (skipped when indefinite access is enabled).
                if !indefinite_access && is_preimage_used(&preimage_bytes) {
                    error!("🚨 Replay attack detected: preimage already used");
                    return 401;
                }

                // 6. Verify the macaroon against the request binding. Scope,
                // method, and expiry enforcement — including the auth-bypass
                // guard — live in l402_middleware, shared with every consumer.
                if preimage_bytes.len() != 32 {
                    error!("❌ Preimage from node is not 32 bytes");
                    return 500;
                }
                let mut preimage_arr = [0u8; 32];
                preimage_arr.copy_from_slice(&preimage_bytes);
                let preimage = lightning::types::payment::PaymentPreimage(preimage_arr);

                match l402::verify_l402_binding(&mac, binding, module.root_key.clone(), preimage) {
                    // Before the claim, so the token still buys what it paid for.
                    Ok(_) if !token_pays(&mac, amount_msat, unbound_msat) => {
                        info!("💸 L402 token paid less than this request costs");
                        return 402;
                    }
                    Ok(_) => {
                        info!("✅ L402 auto-detect verification successful");
                        LAST_PAYMENT_METHOD.with(|m| m.set(Some(PaymentMethod::Lightning)));
                        if indefinite_access {
                            // Subscription mode: allow preimage reuse.
                            return NGX_DECLINED as isize;
                        }
                        // SET NX is the authoritative atomic admission gate.
                        // Ok(false) means another worker already claimed this
                        // preimage — treat as replay and reject.
                        return handle_preimage_claim(store_preimage_as_used(
                            &preimage_bytes,
                            macaroon_timeout,
                        ));
                    }
                    Err(e) => {
                        warn!("⚠️ L402 auto-detect verification failed: {}", e);
                        return 401;
                    }
                }
            }

            // ── Classic path: preimage provided by client ───────────────────
            match utils::parse_l402_header(&auth_str) {
                Ok((mac, preimage)) => {
                    // Fast-fail: known-replayed preimages are rejected before
                    // macaroon verification. Skipped when indefinite access is enabled.
                    if !indefinite_access && is_preimage_used(&preimage.0) {
                        warn!("🚨 Replay attack detected: preimage already used");
                        return 401;
                    }

                    // Verify the macaroon against the request binding — scope,
                    // method, and expiry enforcement (plus the auth-bypass guard)
                    // all live in l402_middleware, shared with every consumer.
                    match l402::verify_l402_binding(
                        &mac,
                        binding,
                        module.root_key.clone(),
                        preimage,
                    ) {
                        // Before the claim, so the token still buys what it paid for.
                        Ok(_) if !token_pays(&mac, amount_msat, unbound_msat) => {
                            info!("💸 L402 token paid less than this request costs");
                            return 402;
                        }
                        Ok(_) => {
                            info!("✅ L402 verification successful");
                            LAST_PAYMENT_METHOD.with(|m| m.set(Some(PaymentMethod::Lightning)));
                            if indefinite_access {
                                // Subscription mode: allow preimage reuse.
                                return NGX_DECLINED as isize;
                            }
                            // SET NX is the authoritative atomic admission gate.
                            // Ok(false) means another worker already claimed this
                            // preimage — treat as replay and reject.
                            return handle_preimage_claim(store_preimage_as_used(
                                &preimage.0,
                                macaroon_timeout,
                            ));
                        }
                        Err(e) => {
                            warn!("⚠️ L402 verification failed: {}", e);
                            return 401;
                        }
                    }
                }
                Err(e) => {
                    warn!("⚠️ Failed to parse L402 header: {}", e);
                    return 401;
                }
            }
        }
    }

    debug!("🚨 No L402 credential presented, sending L402 challenge");
    402
}

/// Nginx module init callback, invoked once at master-process startup.
///
/// # Safety
/// `cycle` must be the valid cycle pointer supplied by Nginx when it invokes
/// the module's init callback. It is null-checked defensively before any
/// dereference; `cycle->log` is guaranteed valid by Nginx at this stage.
pub unsafe extern "C" fn init_module(cycle: *mut ngx_cycle_s) -> isize {
    if cycle.is_null() {
        return -1;
    }

    // SAFETY: `cycle->log` is guaranteed valid by Nginx before invoking
    // module init callbacks; it points to the global error log.
    let log = (*cycle).log;

    // nginx loads a module only into the exact version it was built against,
    // so this is the running nginx. Placed before the `-t` return so a config
    // test shows it too.
    if let Some(w) = ngx_l402_core::nginx_security_warning(nginx_version) {
        ngx_log_error!(NGX_LOG_WARN, log, "ngx_l402: {}", w);
    }

    // `nginx -t` only validates the configuration files. Nothing below reads
    // them: it builds the Tokio runtime, the Lightning backend client and the
    // LNURL cache, all of which exist to serve requests.
    //
    // SAFETY: `ngx_test_config` is set by nginx while parsing `-t` in
    // `ngx_get_options`, before `ngx_init_cycle` invokes any init_module
    // callback. It is read-only from then on, and read here in the
    // single-threaded master before any fork.
    if ngx_test_config != 0 {
        ngx_log_error!(
            NGX_LOG_NOTICE,
            log,
            "ngx_l402: config test, skipping runtime initialisation"
        );
        return NGX_OK as isize;
    }

    // Initialize logger - this is critical for RUST_LOG to work
    let _ = env_logger::try_init();

    install_crash_handler();

    // init_module is one-time master setup, yet nginx re-invokes it in the same
    // master on every `nginx -s reload`, needlessly redoing it (a throwaway Tokio
    // runtime, a discarded DB reopen, a PROCESSED_TOKENS reset that freshly forked
    // workers inherit). Nothing here changes on reload, so run once and no-op reloads.
    static INIT_DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if INIT_DONE.swap(true, std::sync::atomic::Ordering::SeqCst) {
        ngx_log_error!(
            NGX_LOG_INFO,
            log,
            "ngx_l402: reload detected; keeping the existing runtime state"
        );
        return NGX_OK as isize;
    }

    info!("🚀 Starting L402 module initialization");
    ngx_log_error!(NGX_LOG_INFO, log, "Starting module initialization");

    // nginx may already have registered OpenSSL's exit-time cleanup; the fast
    // exit skips it. If not, initialising with OPENSSL_INIT_NO_ATEXIT first
    // stops anything from registering it later, after the fast exit.
    openssl::init();
    if let Err(e) = ngx_l402_core::install_fast_exit() {
        ngx_log_error!(
            NGX_LOG_WARN,
            log,
            "ngx_l402: fast exit unavailable ({}); an exiting worker can crash in library teardown",
            e
        );
    }

    // libsodium's RNG is only thread-safe once initialised, and every 402 mints
    // a macaroon from multiple workers at once. Done here, before nginx forks.
    if let Err(e) = macaroon::initialize() {
        error!("❌ Failed to initialize macaroon crypto: {}", e);
        return -1;
    }

    manifest::init_env_snapshot();

    // Resolve these before fork: nginx clears the environment in workers.
    get_preimage_ttl();
    get_cashu_token_ttl();
    perf_log_enabled();

    // Cache the LN backend type string for structured log lines. We can't
    // read env vars from worker threads, so snapshot it here.
    let _ = LN_BACKEND_LABEL
        .set(std::env::var("LN_CLIENT_TYPE").unwrap_or_else(|_| "LNURL".to_string()));

    // Check if Cashu eCash support is enabled
    let cashu_ecash_support_var =
        std::env::var("CASHU_ECASH_SUPPORT").unwrap_or_else(|_| "false".to_string());
    let cashu_ecash_support = cashu_ecash_support_var.trim().to_lowercase() == "true";

    if cashu_ecash_support {
        info!("🪙 Cashu eCash support is enabled");

        // Initialize Cashu SQLite database
        let db_url = std::env::var("CASHU_DB_PATH")
            .unwrap_or_else(|_| "/var/lib/nginx/cashu_tokens.db".to_string());
        ngx_log_error!(NGX_LOG_INFO, log, "CASHU_DB_PATH: '{}'", db_url);

        match cashu::initialize_cashu(&db_url) {
            Ok(_) => {
                ngx_log_error!(NGX_LOG_INFO, log, "Cashu database initialized successfully");
            }
            Err(e) => {
                ngx_log_error!(NGX_LOG_ERR, log, "Failed to initialize Cashu: {}", e);
            }
        }

        // Initialize whitelisted mints if configured
        if let Ok(whitelisted_mints) = std::env::var("CASHU_WHITELISTED_MINTS") {
            ngx_log_error!(
                NGX_LOG_INFO,
                log,
                "CASHU_WHITELISTED_MINTS: '{}'",
                whitelisted_mints
            );
            match cashu::initialize_whitelisted_mints(&whitelisted_mints) {
                Ok(_) => {
                    ngx_log_error!(
                        NGX_LOG_INFO,
                        log,
                        "Whitelisted mints initialized successfully"
                    );
                }
                Err(e) => {
                    ngx_log_error!(
                        NGX_LOG_ERR,
                        log,
                        "Failed to initialize whitelisted mints: {}",
                        e
                    );
                }
            }
        } else {
            info!("ℹ️ No whitelisted mints configured - all mints will be accepted");
        }

        // Initialize P2PK mode if enabled
        match cashu::initialize_p2pk_mode() {
            Ok(_) => {
                ngx_log_error!(NGX_LOG_INFO, log, "P2PK mode initialization completed");
            }
            Err(e) => {
                ngx_log_error!(NGX_LOG_ERR, log, "Failed to initialize P2PK mode: {}", e);
            }
        }
    } else {
        info!("ℹ️ Cashu eCash support is disabled");
    }

    if MODULE.get().is_none() {
        info!("🔄 Initializing runtime and L402Module");
        openssl_probe::init_openssl_env_vars();
        let rt = match Runtime::new() {
            Ok(rt) => rt,
            Err(e) => {
                ngx_log_error!(
                    NGX_LOG_EMERG,
                    log,
                    "ngx_l402: failed to create runtime: {}",
                    e
                );
                return -1;
            }
        };
        let module = rt.block_on(async {
            let m = L402Module::new().await?;
            if cashu_ecash_support {
                cashu::restore_wallets_state().await;
                cashu::reconcile_pending_proofs().await;
                // Those ran as root; workers run as nginx.
                cashu::reapply_db_ownership();
            }

            // Pre-warm the LNURL client cache in the master process so workers
            // inherit the populated cache after fork(), avoiding HTTP requests
            // inside worker request handlers where spawn_blocking can race with
            // the multi-thread runtime startup and cause a panic.
            //
            // Warm every address workers might use: the global LNURL_ADDRESS
            // (when LN_CLIENT_TYPE=LNURL) AND every per-location `l402_lnurl_addr`
            // directive value, since a location can use LNURL regardless of the
            // global backend type.
            let mut lnurl_addrs: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            if std::env::var("LN_CLIENT_TYPE").unwrap_or_else(|_| "LNURL".to_string()) == "LNURL" {
                if let Ok(addr) = std::env::var("LNURL_ADDRESS") {
                    lnurl_addrs.insert(addr);
                }
            }
            for snap in collect_route_snapshots() {
                if let Some(addr) = snap.lnurl_addr {
                    lnurl_addrs.insert(addr);
                }
            }
            for addr in lnurl_addrs {
                // Pre-warming is purely an optimization (workers create the
                // client lazily anyway), so a transient LNURL outage must never
                // be fatal. Keep the guard as defense in depth: a panic
                // unwinding across the FFI boundary would abort the master.
                let prewarm = std::panic::AssertUnwindSafe(get_or_create_lnurl_client(&addr));
                match futures::FutureExt::catch_unwind(prewarm).await {
                    Ok(Ok(_)) => info!("✅ Pre-warmed LNURL client cache for: {}", addr),
                    Ok(Err(e)) => warn!("⚠️ Failed to pre-warm LNURL cache for {}: {}", addr, e),
                    Err(_) => warn!(
                        "⚠️ LNURL pre-warm panicked for {} (non-fatal); workers will create the client lazily",
                        addr
                    ),
                }
            }

            Ok::<L402Module, String>(m)
        });

        // Startup config errors (missing/short ROOT_KEY, unknown
        // LN_CLIENT_TYPE) land here. Reporting them as `[emerg]`
        // plus -1 is what nginx expects; panicking would abort the master,
        // since there is nothing to unwind into across the FFI boundary.
        let module = match module {
            Ok(m) => m,
            Err(e) => {
                ngx_log_error!(NGX_LOG_EMERG, log, "ngx_l402: {}", e);
                return -1;
            }
        };

        // Record LN client type for cashu redemption. The actual client
        // connection is created lazily inside the redemption thread to avoid
        // inheriting a broken tonic Channel after fork().
        let ln_client_type =
            std::env::var("LN_CLIENT_TYPE").unwrap_or_else(|_| "LNURL".to_string());
        if let Err(e) = cashu::initialize_ln_client(ln_client_type) {
            error!("⚠️ Failed to initialize LN client type for cashu: {}", e);
        }

        info!("✅ L402Module initialized successfully");
        let _ = MODULE.set(module);
    }

    info!("✅ L402 module initialization complete");

    // Splash key observability / testing features so operators can discover
    // them straight from the logs without a trip to the docs.
    info!("📊 Prometheus metrics: expose a route with `l402_metrics;` (e.g. `location = /metrics {{ l402_metrics; }}`) to scrape l402_* counters");
    info!("🌓 Dry-run (shadow) mode: add `l402_dry_run on;` to a protected location to evaluate pricing/challenges/metrics without enforcing payment");

    let redeem_on_lightning = std::env::var("CASHU_REDEEM_ON_LIGHTNING")
        .unwrap_or_else(|_| "false".to_string())
        .trim()
        .to_lowercase()
        == "true";

    if redeem_on_lightning && cashu_ecash_support {
        // Decided here, acted on in a worker: a thread started here would still
        // be running when nginx forks, and the child inherits its locks without
        // the threads that hold them.
        let interval_secs = std::env::var("CASHU_REDEMPTION_INTERVAL_SECS")
            .unwrap_or_else(|_| "3600".to_string())
            .parse::<u64>()
            .unwrap_or(3600);
        let _ = CASHU_REDEEM_INTERVAL.set(interval_secs);
        // Here, while still root: the log directory is root-owned and the
        // redemption loop writes from a worker.
        #[cfg(unix)]
        cashu_redemption_logger::prepare_log_file(cashu::data_dir_owner());
        ngx_log_error!(
            NGX_LOG_INFO,
            log,
            "Automatic Cashu redemption enabled (starts in a worker)"
        );

        // Redemption melts ecash to the configured LN client (LND, CLN, NWC,
        // BOLT12, ECLAIR, or LNURL), which generates the destination invoice. A
        // node backend always has one; only LNURL mode needs an address. So the
        // single static misconfiguration is LNURL mode (the default) with no LNURL
        // address anywhere — warn at boot rather than fail silently here and
        // noisily every redemption cycle.
        let backend = std::env::var("LN_CLIENT_TYPE")
            .unwrap_or_else(|_| "LNURL".to_string())
            .trim()
            .to_uppercase();
        if backend == "LNURL" {
            let has_lnurl_dest = std::env::var("LNURL_ADDRESS")
                .map(|a| !a.trim().is_empty())
                .unwrap_or(false)
                || collect_route_snapshots().iter().any(|s| {
                    s.lnurl_addr
                        .as_deref()
                        .map(|a| !a.trim().is_empty())
                        .unwrap_or(false)
                });
            if !has_lnurl_dest {
                ngx_log_error!(
                    NGX_LOG_WARN,
                    log,
                    "CASHU_REDEEM_ON_LIGHTNING is on in LNURL mode but no LNURL address is configured (no LNURL_ADDRESS and no l402_lnurl_addr); received ecash will accumulate and cannot be melted. Set an LNURL address, use a node LN_CLIENT_TYPE, or set CASHU_REDEEM_ON_LIGHTNING=false."
                );
            }
        }
    }

    0
}

/// Per-worker init, after `fork()`.
///
/// Deliberately does almost nothing: work here runs in every worker, and a
/// failure must not stop one starting. Always returns NGX_OK — returning an
/// error marks the worker unrespawnable and takes the server down with it.
///
/// # Safety
/// Called by nginx once per worker with a valid cycle pointer.
pub unsafe extern "C" fn init_process(cycle: *mut ngx_cycle_s) -> isize {
    let Some(&interval_secs) = CASHU_REDEEM_INTERVAL.get() else {
        return 0; // redemption off — the master decided
    };

    // nginx's log rather than the Rust one, so it is visible either way: a
    // worker that never starts redeeming should not look like one that did.
    if !cycle.is_null() {
        let log = unsafe { (*cycle).log };
        if !log.is_null() {
            ngx_log_error!(NGX_LOG_INFO, log, "Waiting for the Cashu redemption lease");
        }
    }

    start_cashu_redemption_in_worker(interval_secs);
    0
}

/// Start the Cashu redemption loop in this worker, if it wins the lease.
///
/// Exactly one worker should redeem. The lease is an exclusive `flock` on a
/// file beside the wallet database, held for the winner's lifetime and released
/// by the kernel when that worker exits — a crash included.
///
/// Every worker waits on it rather than asking once, because the holder does not
/// always die: on reload the new workers start while the old one is still
/// draining, and it releases the lock only after they would have given up.
fn start_cashu_redemption_in_worker(interval_secs: u64) {
    #[cfg(unix)]
    {
        // From the master: CASHU_DB_PATH is not readable in a worker.
        let Some(db_path) = cashu::db_path() else {
            error!("❌ Cashu database path unknown in this worker — not redeeming");
            return;
        };
        let lock_path = format!("{}.redeem.lock", db_path);

        let _ = std::thread::Builder::new()
            .name("cashu_redeem_lease".into())
            .spawn(move || {
                use std::os::unix::fs::OpenOptionsExt;
                use std::os::unix::io::AsRawFd;

                // O_NOFOLLOW: the lease lives beside the database, so a symlink
                // planted at its path would move the lock somewhere else and
                // silently let two workers redeem at once.
                let file = match std::fs::OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .write(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&lock_path)
                {
                    Ok(f) => f,
                    Err(e) => {
                        error!("❌ Cannot open the redemption lease {}: {}", lock_path, e);
                        return;
                    }
                };

                // Blocking: the kernel parks this thread and wakes exactly one
                // waiter when the holder releases. No polling, and handover is
                // immediate rather than up to an interval late. Only a signal
                // can interrupt it, so retry on EINTR.
                loop {
                    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
                        break;
                    }
                    let err = std::io::Error::last_os_error();
                    if err.kind() != std::io::ErrorKind::Interrupted {
                        error!("❌ Waiting for the Cashu redemption lease failed: {}", err);
                        return;
                    }
                }

                // Held until this worker exits, when the kernel closes the fd
                // and hands the lease to the next waiter.
                std::mem::forget(file);
                info!("🔄 This worker took the Cashu redemption lease");
                spawn_cashu_redemption_thread(interval_secs);
            });
    }

    #[cfg(not(unix))]
    spawn_cashu_redemption_thread(interval_secs);
}

fn spawn_cashu_redemption_thread(interval_secs: u64) {
    {
        // Spawn redemption task in a separate thread to avoid blocking nginx
        let _ = std::thread::Builder::new()
            .name("cashu_redemption".into())
            .spawn(move || {
                info!("🔄 Starting Cashu redemption task");

                // Create a new runtime for this thread
                let thread_rt = Runtime::new().expect("Failed to create thread runtime");

                cashu_redemption_logger::log_redemption("🔄 Cashu redemption task started");

                let mut iteration = 0;
                loop {
                    cashu_redemption_logger::log_redemption(&format!(
                        "DEBUG: Loop iteration starting, iteration was {}",
                        iteration
                    ));
                    iteration += 1;
                    let msg = format!("🔄 Iteration #{} starting", iteration);
                    cashu_redemption_logger::log_redemption(&msg);
                    info!("🔄 Cashu redemption iteration #{} starting...", iteration);

                    // Guarded so a panic here doesn't end the thread and stop all
                    // later redemption cycles.
                    let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                        || {
                            thread_rt.block_on(async {
                                let redeemed = cashu::redeem_to_lightning().await;
                                cashu::sweep_spent_proof_mappings().await;
                                redeemed
                            })
                        },
                    )) {
                        Ok(r) => r,
                        Err(_) => {
                            cashu_redemption_logger::log_redemption(
                                "❌ Panic during redemption — thread kept alive, retrying next cycle",
                            );
                            error!("❌ Panic during Cashu redemption; retrying next cycle");
                            Ok(false)
                        }
                    };

                    match result {
                        Ok(true) => {
                            cashu_redemption_logger::log_redemption(
                                "✅ Successfully redeemed Cashu tokens",
                            );
                            info!("✅ Successfully redeemed Cashu tokens");
                        }
                        Ok(false) => {
                            cashu_redemption_logger::log_redemption("ℹ️ No Cashu tokens to redeem");
                            info!("ℹ️ No Cashu tokens to redeem");
                        }
                        Err(e) => {
                            let msg = format!("❌ Error redeeming Cashu tokens: {}", e);
                            cashu_redemption_logger::log_redemption(&msg);
                            error!("❌ Error redeeming Cashu tokens: {}", e);
                        }
                    }

                    let msg = format!("😴 Sleeping for {} seconds", interval_secs);
                    cashu_redemption_logger::log_redemption(&msg);
                    info!(
                        "😴 Cashu redemption task sleeping for {} seconds",
                        interval_secs
                    );

                    // Use std::thread::sleep instead of tokio::time::sleep
                    cashu_redemption_logger::log_redemption("💤 About to sleep...");
                    let sleep_result = std::panic::catch_unwind(|| {
                        std::thread::sleep(std::time::Duration::from_secs(interval_secs));
                    });
                    cashu_redemption_logger::log_redemption("💤 Sleep completed");

                    if sleep_result.is_err() {
                        cashu_redemption_logger::log_redemption("❌ Sleep panicked!");
                        error!("❌ Sleep panicked!");
                        continue;
                    }

                    cashu_redemption_logger::log_redemption(
                        "⏰ Woke up from sleep, starting next iteration",
                    );
                    info!("⏰ Woke up from sleep");
                }
            });
    }
}

/// Label for the active Lightning backend, cached at init. Shared by the
/// dry-run line and the `l402_log_format json` events so log pipelines can
/// group every structured line by the same value.
fn backend_label() -> &'static str {
    LN_BACKEND_LABEL
        .get()
        .map(String::as_str)
        .unwrap_or("unknown")
}

/// Emit one structured JSON access event. Only called when the location has
/// `l402_log_format json`; field names follow the dry-run line (`event` as
/// discriminator, `route`, `backend`, `auth_state`) so the same log-pipeline
/// queries match both. `extra_fields` is a pre-built fragment of
/// `,"key":value` pairs — every interpolated string value must go through
/// `escape_json` at the call site.
fn log_json_event(event: &str, route: &str, backend: &str, extra_fields: &str) {
    info!(
        "{{\"event\":\"{event}\",\"route\":\"{route}\",\"backend\":\"{backend}\"{extra}}}",
        event = event,
        route = ngx_l402_core::escape_json(route),
        backend = backend,
        extra = extra_fields,
    );
}

/// Handle dry-run (shadow) mode: evaluate everything, log + increment metrics,
/// but never block the request. Always returns [`NGX_DECLINED`] so nginx
/// continues to the next phase and the upstream response is served as 200.
///
/// A synthesised L402 challenge is attached via the `WWW-Authenticate` *and*
/// `X-L402-Dry-Run-Challenge` response headers so operators can inspect the
/// challenge that *would* have been issued without parsing logs. Failure to
/// generate the challenge (e.g. LN backend unreachable) is counted but does
/// not fail the request.
#[allow(clippy::too_many_arguments)]
fn handle_dry_run_passthrough(
    request: *mut ngx_http_request_t,
    log_ref: *mut ngx_log_s,
    module: &L402Module,
    request_path: &str,
    final_amount: i64,
    price_source: &'static str,
    final_lnurl_addr: Option<String>,
    macaroon_timeout: i64,
    caveats: Vec<String>,
    result: isize,
    auth_present: bool,
    invoice_rate_limit: Option<(u32, u64)>,
) -> isize {
    metrics::inc(metrics::Metric::DryRunRequestsTotal);
    if final_amount > 0 {
        metrics::add(metrics::Metric::DryRunPriceMsatSum, final_amount as u64);
    }

    let would_return: u16 = match result {
        r if r == NGX_DECLINED as isize => 200,
        401 => 401,
        402 => 402,
        other if (100..600).contains(&other) => other as u16,
        _ => 0,
    };

    // Check the invoice rate limiter when an invoice *would* be issued.
    // Without this, dry-run mode can hit the LN backend harder than enforce
    // mode — the opposite of what "safe rollout" should mean.
    let client_ip = get_client_ip(request);
    let rate_limited = if would_return == 402 {
        match invoice_rate_limit {
            Some((max_requests, window_secs)) => {
                // SAFETY: `request` is the valid pointer nginx passed to this handler.
                unsafe {
                    warn_if_proxy_header_ignored(request, &client_ip);
                    !check_invoice_rate_limit(request, &client_ip, max_requests, window_secs)
                }
            }
            None => false,
        }
    } else {
        false
    };

    match would_return {
        200 => metrics::inc(metrics::Metric::DryRunWouldAllowTotal),
        400..=402 => metrics::inc(metrics::Metric::DryRunWouldBlockTotal),
        _ => {}
    }
    if rate_limited {
        metrics::inc(metrics::Metric::DryRunRateLimitedTotal);
    }

    let auth_state = match (auth_present, result) {
        (false, _) => "missing",
        (true, r) if r == NGX_DECLINED as isize => "valid",
        (true, _) => "invalid",
    };

    let backend = LN_BACKEND_LABEL
        .get()
        .map(String::as_str)
        .unwrap_or("unknown");

    // Structured JSON line — easy to pick out of nginx error_log with jq/grep
    // and forward to Loki / Splunk / Datadog.
    info!(
        "{{\"event\":\"l402_dry_run\",\"route\":\"{route}\",\"price_msat\":{price},\"price_source\":\"{src}\",\"backend\":\"{backend}\",\"client_ip\":\"{ip}\",\"auth_state\":\"{state}\",\"would_return\":{status},\"rate_limited\":{rl}}}",
        route = ngx_l402_core::escape_json(request_path),
        price = final_amount,
        src = price_source,
        backend = backend,
        ip = ngx_l402_core::escape_json(&client_ip),
        state = auth_state,
        status = would_return,
        rl = rate_limited,
    );

    // SAFETY: `request` is non-null and valid for this handler's lifetime,
    // as guaranteed by nginx before invoking the access handler.
    let req = unsafe { Request::from_ngx_http_request(request) };
    req.add_header_out("X-L402-Dry-Run", "1");

    if would_return == 402 && !rate_limited {
        req.add_header_out("X-L402-Dry-Run-Price-Msat", &final_amount.to_string());

        // Hard cap on the LN backend round-trip. Shadow mode must not add
        // latency to upstream traffic: if the backend stalls we bail out,
        // count a challenge error, and pass the request through without a
        // challenge header.
        const DRY_RUN_CHALLENGE_TIMEOUT: Duration = Duration::from_secs(5);

        let rt = dry_run_runtime();
        let header_result = rt.block_on(async {
            tokio::time::timeout(
                DRY_RUN_CHALLENGE_TIMEOUT,
                module.get_l402_header(caveats, final_amount, macaroon_timeout, final_lnurl_addr),
            )
            .await
        });

        match header_result {
            Ok(Some(header_value)) => {
                req.add_header_out("WWW-Authenticate", &header_value);
                req.add_header_out("X-L402-Dry-Run-Challenge", &header_value);
            }
            Ok(None) => {
                metrics::inc(metrics::Metric::DryRunChallengeErrorsTotal);
                ngx_log_error!(
                    NGX_LOG_WARN,
                    log_ref,
                    "[l402_dry_run] failed to synthesise challenge for {}",
                    request_path
                );
            }
            Err(_) => {
                metrics::inc(metrics::Metric::DryRunChallengeErrorsTotal);
                ngx_log_error!(
                    NGX_LOG_WARN,
                    log_ref,
                    "[l402_dry_run] challenge synthesis timed out after {}s for {}",
                    DRY_RUN_CHALLENGE_TIMEOUT.as_secs(),
                    request_path
                );
            }
        }
    } else if would_return == 402 && rate_limited {
        // Rate-limited: surface the signal without hitting the LN backend.
        req.add_header_out("X-L402-Dry-Run-Price-Msat", &final_amount.to_string());
        req.add_header_out("X-L402-Dry-Run-Rate-Limited", "1");
        if let Some((_, window_secs)) = invoice_rate_limit {
            req.add_header_out("X-L402-Dry-Run-Retry-After", &window_secs.to_string());
        }
        ngx_log_error!(
            NGX_LOG_WARN,
            log_ref,
            "[l402_dry_run] invoice rate limit exceeded for IP={} path={}",
            client_ip,
            request_path
        );
    }
    // `would_return` 200/401 fall through with just `X-L402-Dry-Run: 1`:
    // no price leak on paid-valid, no challenge replay on bad token.

    NGX_DECLINED as isize
}

fn dry_run_runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        match tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("FATAL: failed to create tokio runtime: {}", e);
                std::process::abort();
            }
        }
    })
}

/// Content-phase handler for `l402_metrics`. Serves the Prometheus text
/// exposition format at the configured location (e.g. `/metrics`) via
/// `send_body` (GET/HEAD only, else 405).
///
/// # Safety
/// `r` must be the non-null, valid request pointer Nginx passes to
/// content-phase handlers; it stays valid for the handler's lifetime.
pub unsafe extern "C" fn l402_metrics_content_handler(r: *mut ngx_http_request_t) -> ngx_int_t {
    let body = metrics::render();
    unsafe { send_body(r, &body, "text/plain; version=0.0.4; charset=utf-8", &[]) }
}

/// Directive handler for `l402_payment_html on|off;`.
///
/// `off` serves the 402 with its `WWW-Authenticate` (and `X-Cashu`) headers but
/// an empty body — the API/agent shape, where an HTML page is dead weight the
/// client discards. `on` (the default) keeps the browser payment page.
///
/// # Safety
///
/// An nginx config-parsing callback. `cf`, `conf`, and `(*cf).args` are
/// guaranteed valid and non-null by nginx for the duration of the call, and
/// `NGX_CONF_TAKE1` guarantees exactly one argument at `args.add(1)`.
pub unsafe extern "C" fn ngx_http_l402_payment_html_set(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    conf: *mut c_void,
) -> *mut c_char {
    // SAFETY: `cf`, `conf`, and `(*cf).args` are guaranteed valid by Nginx
    // during config-parsing callbacks. `args.add(1)` is safe because
    // NGX_CONF_TAKE1 ensures exactly one argument is present.
    unsafe {
        let conf = &mut *(conf as *mut ModuleConfig);
        let args = (*(*cf).args).elts as *mut ngx_str_t;
        let val = (*args.add(1)).to_str().unwrap_or_default().trim();

        if val.eq_ignore_ascii_case("on")
            || val.eq_ignore_ascii_case("true")
            || val.eq_ignore_ascii_case("1")
            || val.eq_ignore_ascii_case("yes")
        {
            conf.payment_html = Some(true);
        } else if val.eq_ignore_ascii_case("off")
            || val.eq_ignore_ascii_case("false")
            || val.eq_ignore_ascii_case("0")
            || val.eq_ignore_ascii_case("no")
        {
            conf.payment_html = Some(false);
            info!("⚙️ l402_payment_html off — 402 responses carry headers only, no HTML body");
        } else {
            error!(
                "Invalid l402_payment_html value: '{}' (expected on/off)",
                val
            );
            return c"l402_payment_html: expected 'on' or 'off'".as_ptr() as *mut c_char;
        }
    }
    std::ptr::null_mut()
}

/// Directive handler for `l402_dry_run on|off;`.
///
/// # Safety
/// `cf` and `conf` are the valid, non-null pointers Nginx passes to
/// directive-parsing callbacks; `conf` points to this location's
/// `ModuleConfig`. `(*cf).args` holds exactly one argument because the
/// directive is declared `NGX_CONF_TAKE1`.
pub unsafe extern "C" fn ngx_http_l402_dry_run_set(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    conf: *mut c_void,
) -> *mut c_char {
    // SAFETY: `cf`, `conf`, and `(*cf).args` are guaranteed valid by Nginx
    // during config-parsing callbacks. `args.add(1)` is safe because
    // NGX_CONF_TAKE1 ensures exactly one argument is present.
    unsafe {
        let conf = &mut *(conf as *mut ModuleConfig);
        let args = (*(*cf).args).elts as *mut ngx_str_t;
        let val = (*args.add(1)).to_str().unwrap_or_default();

        if val.eq_ignore_ascii_case("on") {
            conf.dry_run = Some(true);
            info!("⚙️ l402_dry_run enabled (shadow mode — requests will pass through)");
        } else if val.eq_ignore_ascii_case("off") {
            conf.dry_run = Some(false);
        } else {
            error!("Invalid l402_dry_run value: '{}' (expected on/off)", val);
            return c"l402_dry_run: expected 'on' or 'off'".as_ptr() as *mut c_char;
        }
    }
    std::ptr::null_mut()
}

/// Directive handler for `l402_log_format json|text;`.
///
/// `json` emits one structured line per L402 access event (verify, challenge,
/// challenge error, rate-limited) with the same field names as the dry-run
/// line. `text` (the default) keeps the free-form logs. Opt-in per location;
/// an inner location can force `text` when an outer scope set `json`.
///
/// # Safety
/// `cf` and `conf` are the valid, non-null pointers Nginx passes to
/// directive-parsing callbacks; `conf` points to this location's
/// `ModuleConfig`. `(*cf).args` holds exactly one argument because the
/// directive is declared `NGX_CONF_TAKE1`.
pub unsafe extern "C" fn ngx_http_l402_log_format_set(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    conf: *mut c_void,
) -> *mut c_char {
    // SAFETY: `cf`, `conf`, and `(*cf).args` are guaranteed valid by Nginx
    // during config-parsing callbacks. `args.add(1)` is safe because
    // NGX_CONF_TAKE1 ensures exactly one argument is present.
    unsafe {
        let conf = &mut *(conf as *mut ModuleConfig);
        let args = (*(*cf).args).elts as *mut ngx_str_t;
        let val = (*args.add(1)).to_str().unwrap_or_default();

        if val.eq_ignore_ascii_case("json") {
            conf.log_format_json = Some(true);
            info!("⚙️ l402_log_format json enabled (structured access logs)");
        } else if val.eq_ignore_ascii_case("text") {
            conf.log_format_json = Some(false);
        } else {
            error!(
                "Invalid l402_log_format value: '{}' (expected json/text)",
                val
            );
            return c"l402_log_format: expected 'json' or 'text'".as_ptr() as *mut c_char;
        }
    }
    std::ptr::null_mut()
}

/// Directive handler for `l402_indefinite_access on|off;`.
///
/// # Safety
/// `cf` and `conf` are the valid, non-null pointers Nginx passes to
/// directive-parsing callbacks; `conf` points to this location's
/// `ModuleConfig`. `(*cf).args` holds exactly one argument because the
/// directive is declared `NGX_CONF_TAKE1`.
pub unsafe extern "C" fn ngx_http_l402_indefinite_access_set(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    conf: *mut c_void,
) -> *mut c_char {
    // SAFETY: `cf`, `conf`, and `(*cf).args` are guaranteed valid by Nginx
    // during config-parsing callbacks. `args.add(1)` is safe because
    // NGX_CONF_TAKE1 ensures exactly one argument is present.
    unsafe {
        let conf = &mut *(conf as *mut ModuleConfig);
        let args = (*(*cf).args).elts as *mut ngx_str_t;
        let val = (*args.add(1)).to_str().unwrap_or_default();

        if val.eq_ignore_ascii_case("on")
            || val.eq_ignore_ascii_case("true")
            || val.eq_ignore_ascii_case("1")
            || val.eq_ignore_ascii_case("yes")
        {
            conf.indefinite_access = Some(true);
            info!("⚙️ l402_indefinite_access enabled — preimage replay check disabled for this location");
        } else if val.eq_ignore_ascii_case("off")
            || val.eq_ignore_ascii_case("false")
            || val.eq_ignore_ascii_case("0")
            || val.eq_ignore_ascii_case("no")
        {
            conf.indefinite_access = Some(false);
        } else {
            error!(
                "Invalid l402_indefinite_access value: '{}' (expected on/off)",
                val
            );
            return c"l402_indefinite_access: expected 'on' or 'off'".as_ptr() as *mut c_char;
        }
    }
    std::ptr::null_mut()
}

/// Directive handler for `l402_metrics;` (no args). Registers the metrics
/// content handler for the location.
///
/// # Safety
/// `cf` is the valid config pointer Nginx passes to directive-parsing
/// callbacks; the core location config obtained through it is null-checked
/// before its handler slot is written. The `conf` argument is unused.
pub unsafe extern "C" fn ngx_http_l402_metrics_set(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    _conf: *mut c_void,
) -> *mut c_char {
    // SAFETY: `cf` is guaranteed valid by Nginx during config parsing.
    // `ngx_http_conf_get_module_loc_conf` requires a valid module reference.
    // `ngx_http_core_module` is a static global defined by nginx core.
    unsafe {
        let clcf: *mut ngx::ffi::ngx_http_core_loc_conf_t =
            NgxHttpCoreModule::location_conf_mut(&*cf)
                .map(|r| r as *mut _)
                .unwrap_or(std::ptr::null_mut());
        if clcf.is_null() {
            return c"l402_metrics: missing core loc conf".as_ptr() as *mut c_char;
        }
        // Refuse to silently clobber a content handler registered by another
        // directive (e.g. `proxy_pass`, `return`, `alias` + `try_files`, etc.).
        // Fail fast at `nginx -t` rather than surprise operators at runtime.
        if (*clcf).handler.is_some() {
            error!("l402_metrics: another content handler is already registered for this location");
            return c"l402_metrics: conflicts with another content handler in this location".as_ptr()
                as *mut c_char;
        }
        (*clcf).handler = Some(l402_metrics_content_handler);
    }
    info!("⚙️ l402_metrics endpoint registered");
    std::ptr::null_mut()
}

/// Directive handler for `l402_manifest;` (no args). Registers the manifest
/// content handler for the location.
///
/// # Safety
/// Same guarantees as `ngx_http_l402_metrics_set`: `cf` is the valid config
/// pointer Nginx passes to directive-parsing callbacks, and the core
/// location config obtained through it is null-checked before use.
pub unsafe extern "C" fn ngx_http_l402_manifest_set(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    _conf: *mut c_void,
) -> *mut c_char {
    // SAFETY: same guarantees as `ngx_http_l402_metrics_set` above.
    unsafe {
        let clcf: *mut ngx::ffi::ngx_http_core_loc_conf_t =
            NgxHttpCoreModule::location_conf_mut(&*cf)
                .map(|r| r as *mut _)
                .unwrap_or(std::ptr::null_mut());
        if clcf.is_null() {
            return c"l402_manifest: missing core loc conf".as_ptr() as *mut c_char;
        }
        if (*clcf).handler.is_some() {
            error!(
                "l402_manifest: another content handler is already registered for this location"
            );
            return c"l402_manifest: conflicts with another content handler in this location"
                .as_ptr() as *mut c_char;
        }
        (*clcf).handler = Some(l402_manifest_content_handler);
    }
    info!("⚙️ l402_manifest endpoint registered (.well-known/l402-services capability manifest)");
    std::ptr::null_mut()
}

/// Directive handler for `l402_manifest_hide;` (no args). Excludes the
/// location from the `.well-known/l402-services` capability manifest.
///
/// # Safety
/// `conf` must point to this location's `ModuleConfig`, which Nginx
/// guarantees is valid and non-null during directive-parsing callbacks.
pub unsafe extern "C" fn ngx_http_l402_manifest_hide_set(
    _cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    conf: *mut c_void,
) -> *mut c_char {
    // SAFETY: `conf` points to this location's ModuleConfig, guaranteed
    // valid by nginx during directive parsing.
    unsafe {
        let conf = &mut *(conf as *mut ModuleConfig);
        conf.manifest_hidden = true;
    }
    info!("⚙️ l402_manifest_hide: excluding this route from /.well-known/l402-services");
    std::ptr::null_mut()
}

/// Send a text body from a GET/HEAD content handler: rejects other methods
/// with 405, discards the request body, then sends `body` with
/// `content_type` plus any `extra_headers`. Shared by the metrics, manifest
/// and introspection handlers so buffer/chain/HEAD handling lives in one
/// place.
///
/// # Safety
/// `r` must be the non-null, valid request pointer Nginx passes to
/// content-phase handlers; it stays valid for the call's lifetime.
unsafe fn send_body(
    r: *mut ngx_http_request_t,
    body: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
) -> ngx_int_t {
    // SAFETY: nginx passes a non-null, valid request pointer to content
    // phase handlers for the lifetime of the call.
    let r_ref = unsafe { &mut *r };

    let method = r_ref.method as u32;
    if method & (NGX_HTTP_GET | NGX_HTTP_HEAD) == 0 {
        return NGX_HTTP_NOT_ALLOWED as ngx_int_t;
    }

    let rc = unsafe { ngx_http_discard_request_body(r) };
    if rc != NGX_OK as ngx_int_t {
        return rc;
    }

    let head = unsafe { is_head(r) };
    // SAFETY: `r` is valid; `Request::from_ngx_http_request` just wraps the
    // pointer, `pool()` returns a Pool tied to the request lifetime.
    let req = unsafe { Request::from_ngx_http_request(r) };
    let pool = req.pool();

    let Some(mut buf) = pool.create_buffer_from_str(body) else {
        return NGX_HTTP_INTERNAL_SERVER_ERROR as ngx_int_t;
    };
    buf.set_last_buf(true);
    buf.set_last_in_chain(true);

    let chain = pool.alloc_type::<ngx_chain_t>();
    if chain.is_null() {
        return NGX_HTTP_INTERNAL_SERVER_ERROR as ngx_int_t;
    }
    // SAFETY: `chain` was just allocated from the request pool.
    unsafe {
        (*chain).buf = buf.as_ngx_buf_mut();
        (*chain).next = std::ptr::null_mut();
    }

    req.set_status(HTTPStatus::OK);
    req.set_content_length_n(body.len());
    let _ = req.add_header_out("Content-Type", content_type);
    for (name, value) in extra_headers {
        let _ = req.add_header_out(name, value);
    }

    let status = req.send_header();
    if status.0 == NGX_ERROR as ngx_int_t || status.0 > NGX_OK as ngx_int_t || head {
        return status.0;
    }

    // SAFETY: `chain` is non-null, initialised, and lives for the request
    // via the request pool.
    unsafe { req.output_filter(&mut *chain).0 }
}

/// `send_body` with an `application/json` content type.
///
/// # Safety
/// Same contract as `send_body`.
unsafe fn send_json(
    r: *mut ngx_http_request_t,
    body: &str,
    extra_headers: &[(&str, &str)],
) -> ngx_int_t {
    unsafe { send_body(r, body, "application/json; charset=utf-8", extra_headers) }
}

/// Content-phase handler for `l402_manifest`. Serves the
/// `.well-known/l402-services` capability manifest as JSON via `send_json`
/// (GET/HEAD only, else 405). The manifest is rebuilt on every request —
/// cheap because the registry is in-process and small (one entry per
/// l402-protected location).
///
/// # Safety
/// `r` must be the non-null, valid request pointer Nginx passes to
/// content-phase handlers; it stays valid for the handler's lifetime.
pub unsafe extern "C" fn l402_manifest_content_handler(r: *mut ngx_http_request_t) -> ngx_int_t {
    let body = manifest::render(&collect_route_snapshots());
    unsafe { send_json(r, &body, &[]) }
}

/// Read each registered route's `ModuleConfig` and build a snapshot. Called
/// at request time so post-merge values (amount_msat, rate_limit, …) are
/// reflected.
fn collect_route_snapshots() -> Vec<manifest::RouteSnapshot> {
    let Ok(registry) = manifest_registry().lock() else {
        return Vec::new();
    };
    registry
        .iter()
        .filter_map(|entry| {
            if entry.conf.0.is_null() {
                return None;
            }
            // SAFETY: the pointer was captured during config parse; the
            // pointee lives in nginx's cycle pool for the lifetime of the
            // worker process. No mutable aliasing — we hold a shared ref.
            let conf = unsafe { &*entry.conf.0 };
            if !conf.enable.unwrap_or(false) {
                // `l402 off;` in a child location overrides a parent `on`.
                return None;
            }
            Some(manifest::RouteSnapshot {
                path: entry.path.clone(),
                price_msat: conf.amount_msat,
                price_msat_per_mib: conf.amount_msat_per_mib,
                macaroon_timeout: conf.macaroon_timeout,
                lnurl_addr: conf.lnurl_addr.clone(),
                realm: conf.realm.clone(),
                rate_limit: conf.invoice_rate_limit,
                auto_detect_payment: conf.auto_detect_payment.unwrap_or(false),
                mcp: conf
                    .mcp_charged_methods()
                    .map(|charged_methods| manifest::McpSnapshot {
                        charged_methods,
                        tools: conf.mcp_tools.clone(),
                    }),
                hidden: conf.manifest_hidden,
            })
        })
        .collect()
}

/// `l402_info_endpoint;` (no args): registers the introspection content
/// handler for the location.
///
/// # Safety
/// Same guarantees as `ngx_http_l402_manifest_set`: `cf` is the valid config
/// pointer Nginx passes to directive-parsing callbacks, and the core
/// location config obtained through it is null-checked before use.
pub unsafe extern "C" fn ngx_http_l402_info_endpoint_set(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    _conf: *mut c_void,
) -> *mut c_char {
    // SAFETY: same guarantees as `ngx_http_l402_manifest_set` above.
    unsafe {
        let clcf: *mut ngx::ffi::ngx_http_core_loc_conf_t =
            NgxHttpCoreModule::location_conf_mut(&*cf)
                .map(|r| r as *mut _)
                .unwrap_or(std::ptr::null_mut());
        if clcf.is_null() {
            return c"l402_info_endpoint: missing core loc conf".as_ptr() as *mut c_char;
        }
        if (*clcf).handler.is_some() {
            error!("l402_info_endpoint: another content handler is already registered for this location");
            return c"l402_info_endpoint: conflicts with another content handler in this location"
                .as_ptr() as *mut c_char;
        }
        (*clcf).handler = Some(l402_info_content_handler);
    }
    info!("⚙️ l402_info_endpoint registered (runtime config introspection)");
    std::ptr::null_mut()
}

/// Content-phase handler for `l402_info_endpoint`. Serves the introspection
/// document as JSON via `send_json` (GET/HEAD only, else 405), rebuilt per
/// request — cheap because the registry is in-process and small (one entry
/// per l402-protected location).
///
/// No module-level auth by design; operators restrict the location with
/// standard nginx access controls (`allow`/`deny`, `auth_basic`, a
/// localhost-only server).
///
/// # Safety
/// `r` must be the non-null, valid request pointer Nginx passes to
/// content-phase handlers; it stays valid for the handler's lifetime.
pub unsafe extern "C" fn l402_info_content_handler(r: *mut ngx_http_request_t) -> ngx_int_t {
    let global = ngx_l402_core::GlobalInfo {
        backend: backend_label().to_string(),
        redis_configured: REDIS_URL.get().is_some(),
        cashu_enabled: manifest::cashu_enabled(),
    };
    let locations = collect_info_locations();
    let body = ngx_l402_core::render_info(&global, &locations);

    // The document maps the protected surface; shared caches must not keep it.
    unsafe { send_json(r, &body, &[("Cache-Control", "no-store")]) }
}

/// Walks the same route registry as the capability manifest, so
/// reload-clearing and post-merge semantics are identical.
fn collect_info_locations() -> Vec<ngx_l402_core::LocationInfo> {
    let Ok(registry) = manifest_registry().lock() else {
        return Vec::new();
    };
    registry
        .iter()
        .filter_map(|entry| {
            if entry.conf.0.is_null() {
                return None;
            }
            // SAFETY: the pointer was captured during config parse; the
            // pointee lives in nginx's cycle pool for the lifetime of the
            // worker process. No mutable aliasing — we hold a shared ref.
            let conf = unsafe { &*entry.conf.0 };
            if !conf.enable.unwrap_or(false) {
                return None;
            }
            Some(ngx_l402_core::LocationInfo {
                path: entry.path.clone(),
                dry_run: conf.dry_run.unwrap_or(false),
                indefinite_access: conf.indefinite_access.unwrap_or(false),
                auto_detect_payment: conf.auto_detect_payment.unwrap_or(false),
                default_amount_msat: conf.amount_msat,
                macaroon_timeout_secs: conf.macaroon_timeout,
                manifest_hidden: conf.manifest_hidden,
            })
        })
        .collect()
}

/// Directive handler for `l402 on|off;`. Enables L402 for the location and
/// registers it in the manifest route registry.
///
/// # Safety
/// `cf` and `conf` are the valid, non-null pointers Nginx passes to
/// directive-parsing callbacks; `conf` points to this location's
/// `ModuleConfig`. `(*cf).args` holds exactly one argument because the
/// directive is declared `NGX_CONF_TAKE1`.
pub unsafe extern "C" fn ngx_http_l402_set(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    conf: *mut c_void,
) -> *mut c_char {
    // SAFETY: `cf`, `conf`, and `(*cf).args` are guaranteed valid by Nginx
    // during config-parsing callbacks. `args.add(1)` is safe because
    // NGX_CONF_TAKE1 ensures exactly one argument is present.
    unsafe {
        let conf_ptr = conf as *mut ModuleConfig;
        let conf = &mut *conf_ptr;
        let args = (*(*cf).args).elts as *mut ngx_str_t;

        let val = (*args.add(1))
            .to_str()
            .unwrap_or_default()
            .trim()
            .to_lowercase();

        match val.as_str() {
            "on" | "true" | "1" | "yes" => {
                conf.enable = Some(true);
                info!("⚙️ Enabled L402 for this location");
                // Snapshot the location's path now and remember the conf
                // pointer; the `.well-known/l402-services` handler re-reads the conf
                // at request time so post-merge values (amount_msat, etc.)
                // are picked up correctly.
                if let Some(path) = location_name_str(cf) {
                    if let Ok(mut reg) = manifest_registry().lock() {
                        // Skip dup entries — `l402 on;` could appear more
                        // than once in pathological configs.
                        if !reg.iter().any(|r| r.path == path && r.conf.0 == conf_ptr) {
                            reg.push(RouteRegistration {
                                path,
                                conf: ConfPtr(conf_ptr),
                            });
                        }
                    }
                }
            }
            "off" | "false" | "0" | "no" => {
                conf.enable = Some(false);
                info!("⚙️ Disabled L402 for this location");
            }
            _ => {
                error!("❌ Invalid l402 configuration value: {}", val);
            }
        }
    };

    std::ptr::null_mut()
}

/// Read the current location's name (path) from the core loc conf during
/// directive parsing. Returns `None` if nginx hasn't populated `name` yet
/// (e.g. directive used outside a `location` block).
unsafe fn location_name_str(cf: *mut ngx_conf_t) -> Option<String> {
    let clcf: *mut ngx::ffi::ngx_http_core_loc_conf_t = NgxHttpCoreModule::location_conf_mut(&*cf)
        .map(|r| r as *mut _)
        .unwrap_or(std::ptr::null_mut());
    if clcf.is_null() {
        return None;
    }
    let name: ngx_str_t = (*clcf).name;
    if name.len == 0 || name.data.is_null() {
        return None;
    }
    let slice = std::slice::from_raw_parts(name.data, name.len);
    Some(String::from_utf8_lossy(slice).into_owned())
}

/// Directive handler for `l402_amount_msat_default <msat>;`.
///
/// # Safety
/// `cf` and `conf` are the valid, non-null pointers Nginx passes to
/// directive-parsing callbacks; `conf` points to this location's
/// `ModuleConfig`. `(*cf).args` holds exactly one argument because the
/// directive is declared `NGX_CONF_TAKE1`.
pub unsafe extern "C" fn ngx_http_l402_amount_set(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    conf: *mut c_void,
) -> *mut c_char {
    // SAFETY: `cf`, `conf`, and `(*cf).args` are guaranteed valid by Nginx
    // during config-parsing callbacks. `args.add(1)` is safe because
    // NGX_CONF_TAKE1 ensures exactly one argument is present.
    unsafe {
        let conf = &mut *(conf as *mut ModuleConfig);
        let args = (*(*cf).args).elts as *mut ngx_str_t;

        let val = (*args.add(1)).to_str().unwrap_or_default();

        // Refused here rather than logged: a location left without a price
        // answers every request with a 500, or silently takes its parent's.
        let Some(amount) = val.parse::<i64>().ok().filter(|a| *a > 0) else {
            return conf_error(
                cf,
                &format!("l402_amount_msat_default: \"{val}\" must be a positive msat amount"),
            );
        };
        conf.amount_msat = amount;
        info!("⚙️ Set L402 amount_msat to {}", amount);
    };

    std::ptr::null_mut()
}

/// Directive handler for `l402_amount_msat_per_mib <msat>;`.
///
/// # Safety
/// `cf` and `conf` are the valid, non-null pointers Nginx passes to
/// directive-parsing callbacks; `conf` points to this location's
/// `ModuleConfig`. `(*cf).args` holds exactly one argument because the
/// directive is declared `NGX_CONF_TAKE1`.
pub unsafe extern "C" fn ngx_http_l402_per_mib_set(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    conf: *mut c_void,
) -> *mut c_char {
    // SAFETY: as documented above; `args.add(1)` exists under NGX_CONF_TAKE1.
    unsafe {
        let conf = &mut *(conf as *mut ModuleConfig);
        let args = (*(*cf).args).elts as *mut ngx_str_t;
        let val = (*args.add(1)).to_str().unwrap_or_default();
        let Some(rate) = val.parse::<i64>().ok().filter(|r| *r > 0) else {
            return conf_error(
                cf,
                &format!("l402_amount_msat_per_mib: \"{val}\" must be a positive msat amount"),
            );
        };
        conf.amount_msat_per_mib = Some(rate);
    }
    std::ptr::null_mut()
}

/// Directive handler for `l402_size_from <url>;`.
///
/// # Safety
/// `cf` and `conf` are the valid, non-null pointers Nginx passes to
/// directive-parsing callbacks; `conf` points to this location's
/// `ModuleConfig`. `(*cf).args` holds exactly one argument because the
/// directive is declared `NGX_CONF_TAKE1`.
pub unsafe extern "C" fn ngx_http_l402_size_from_set(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    conf: *mut c_void,
) -> *mut c_char {
    // SAFETY: as documented above; `args.add(1)` exists under NGX_CONF_TAKE1.
    unsafe {
        let conf = &mut *(conf as *mut ModuleConfig);
        let args = (*(*cf).args).elts as *mut ngx_str_t;
        let val = (*args.add(1)).to_str().unwrap_or_default();
        match ngx_l402_core::parse_size_from(val) {
            Ok(base) => conf.size_from = Some(base),
            Err(e) => return conf_error(cf, &format!("l402_size_from: {e}")),
        }
    }
    std::ptr::null_mut()
}

/// Directive handler for `l402_macaroon_timeout <seconds>;`.
///
/// # Safety
/// `cf` and `conf` are the valid, non-null pointers Nginx passes to
/// directive-parsing callbacks; `conf` points to this location's
/// `ModuleConfig`. `(*cf).args` holds exactly one argument because the
/// directive is declared `NGX_CONF_TAKE1`.
pub unsafe extern "C" fn ngx_http_l402_timeout_set(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    conf: *mut c_void,
) -> *mut c_char {
    // SAFETY: `cf`, `conf`, and `(*cf).args` are guaranteed valid by Nginx
    // during config-parsing callbacks. `args.add(1)` is safe because
    // NGX_CONF_TAKE1 ensures exactly one argument is present.
    unsafe {
        let conf = &mut *(conf as *mut ModuleConfig);
        let args = (*(*cf).args).elts as *mut ngx_str_t;

        let val = (*args.add(1)).to_str().unwrap_or_default();

        match val.parse::<i64>() {
            Ok(timeout) if timeout >= 0 => {
                // Allow 0 (no timeout)
                conf.macaroon_timeout = timeout;
                if timeout == 0 {
                    info!("⚙️ Set L402 macaroon timeout to never expire (0)");
                } else {
                    info!("⚙️ Set L402 macaroon timeout to {} seconds", timeout);
                }
            }
            _ => {
                error!("❌ Invalid macaroon_timeout configuration value: {}", val);
                return std::ptr::null_mut();
            }
        }
    };

    std::ptr::null_mut()
}

/// Directive handler for `l402_lnurl_addr <address>;`. Falls back to the
/// `LNURL_ADDRESS` env var when the config value is empty.
///
/// # Safety
/// `cf` and `conf` are the valid, non-null pointers Nginx passes to
/// directive-parsing callbacks; `conf` points to this location's
/// `ModuleConfig`. `(*cf).args` holds exactly one argument because the
/// directive is declared `NGX_CONF_TAKE1`.
pub unsafe extern "C" fn ngx_http_l402_lnurl_set(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    conf: *mut c_void,
) -> *mut c_char {
    // SAFETY: `cf`, `conf`, and `(*cf).args` are guaranteed valid by Nginx
    // during config-parsing callbacks. `args.add(1)` is safe because
    // NGX_CONF_TAKE1 ensures exactly one argument is present.
    unsafe {
        let conf = &mut *(conf as *mut ModuleConfig);
        let args = (*(*cf).args).elts as *mut ngx_str_t;

        let val_raw = (*args.add(1)).to_str().unwrap_or_default();
        let val = val_raw.trim();

        let lnurl_addr = if !val.is_empty() {
            val.to_string()
        } else {
            match std::env::var("LNURL_ADDRESS") {
                Ok(env_val) if !env_val.is_empty() => env_val,
                _ => {
                    error!("❌ LNURL_ADDRESS environment variable is not set and no value provided in config");
                    return c"LNURL_ADDRESS environment variable is not set".as_ptr()
                        as *mut c_char;
                }
            }
        };

        conf.lnurl_addr = Some(lnurl_addr.clone());
        conf.lnurl_at = Some(conf_position(cf));
        info!("Set L402 LNURL address to: {}", lnurl_addr);
    }

    std::ptr::null_mut()
}

/// The "file:line" nginx is reading, as it prints them in its own errors.
///
/// # Safety
/// `cf` is the valid pointer nginx passes to a directive handler.
unsafe fn conf_position(cf: *mut ngx_conf_t) -> String {
    // SAFETY: nginx sets `conf_file` before calling any directive handler.
    unsafe {
        let file = &*(*cf).conf_file;
        format!(
            "{}:{}",
            file.file.name.to_str().unwrap_or_default(),
            file.line
        )
    }
}

/// Copy `msg` into the config pool as a C string for a directive handler to
/// return. nginx prints it after `"<directive>" directive`, with file and line,
/// and unlike a static string it can name the offending value.
///
/// # Safety
/// `cf` must be the valid config pointer nginx passes to directive handlers.
unsafe fn conf_error(cf: *mut ngx_conf_t, msg: &str) -> *mut c_char {
    // SAFETY: the pool outlives the parse, which is as long as nginx reads the
    // message; the copy writes `len + 1` bytes into a `len + 1` allocation.
    unsafe {
        let buf = ngx::ffi::ngx_pnalloc((*cf).pool, msg.len() + 1) as *mut u8;
        if buf.is_null() {
            return c"out of memory".as_ptr() as *mut c_char;
        }
        std::ptr::copy_nonoverlapping(msg.as_ptr(), buf, msg.len());
        *buf.add(msg.len()) = 0;
        buf as *mut c_char
    }
}

/// Directive handler for `l402_tenant <id> lnurl=<address>;` at http level.
///
/// # Safety
/// `cf` is the valid, non-null pointer nginx passes to directive-parsing
/// callbacks, and `(*cf).args` holds `nelts` arguments, the first being the
/// directive name.
pub unsafe extern "C" fn ngx_http_l402_tenant_set(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    _conf: *mut c_void,
) -> *mut c_char {
    // SAFETY: nginx guarantees `cf` and its `args` array for the duration of
    // the call; indices stay below `nelts`.
    unsafe {
        let args = (*(*cf).args).elts as *const ngx_str_t;
        let words: Vec<&str> = (1..(*(*cf).args).nelts)
            .map(|i| (*args.add(i)).to_str().unwrap_or_default())
            .collect();

        let defined = ngx_l402_core::parse_tenant(&words).and_then(|tenant| {
            tenant_registry()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .define(tenant)
        });
        match defined {
            Ok(()) => std::ptr::null_mut(),
            Err(e) => conf_error(cf, &e.to_string()),
        }
    }
}

/// Directive handler for `l402_tenant_ref <id>;`. Only records the name;
/// `merge` resolves it once every `l402_tenant` has been parsed.
///
/// # Safety
/// `cf` and `conf` are the valid, non-null pointers nginx passes to
/// directive-parsing callbacks; `conf` points to this location's
/// `ModuleConfig`. `(*cf).args` holds exactly one argument because the
/// directive is declared `NGX_CONF_TAKE1`.
pub unsafe extern "C" fn ngx_http_l402_tenant_ref_set(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    conf: *mut c_void,
) -> *mut c_char {
    // SAFETY: as documented above; `args.add(1)` exists under NGX_CONF_TAKE1.
    unsafe {
        let conf = &mut *(conf as *mut ModuleConfig);
        if conf.tenant_ref.is_some() {
            return c"is duplicate".as_ptr() as *mut c_char;
        }
        let args = (*(*cf).args).elts as *const ngx_str_t;
        let id = (*args.add(1)).to_str().unwrap_or_default().trim();
        if id.is_empty() {
            return c"needs a tenant name".as_ptr() as *mut c_char;
        }
        conf.tenant_ref = Some(id.to_string());
        conf.lnurl_at = Some(conf_position(cf));
    }
    std::ptr::null_mut()
}

/// `l402_realm "<name>";` — opt into location-scoped macaroon binding so one
/// payment authorizes every path this location serves (see `request_binding`).
///
/// # Safety
///
/// An nginx config-parsing callback. `cf`, `conf`, and `(*cf).args` are
/// guaranteed valid and non-null by nginx for the duration of the call, and
/// `NGX_CONF_TAKE1` guarantees exactly one argument at `args.add(1)`.
pub unsafe extern "C" fn ngx_http_l402_realm_set(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    conf: *mut c_void,
) -> *mut c_char {
    // SAFETY: `cf`, `conf`, and `(*cf).args` are guaranteed valid by Nginx
    // during config-parsing callbacks. `args.add(1)` is safe because
    // NGX_CONF_TAKE1 ensures exactly one argument is present.
    unsafe {
        let conf = &mut *(conf as *mut ModuleConfig);
        let args = (*(*cf).args).elts as *mut ngx_str_t;
        let val = (*args.add(1)).to_str().unwrap_or_default().trim();

        // The name goes verbatim into the `Realm = <name>` caveat, which is
        // compared by exact match. Reject empty / whitespace / control chars so
        // the caveat can't be malformed or ambiguous. Fails config parse (closed).
        if val.is_empty() || val.chars().any(|c| c.is_whitespace() || c.is_control()) {
            error!(
                "❌ l402_realm requires a non-empty name with no whitespace or control characters"
            );
            return c"l402_realm requires a non-empty name without whitespace".as_ptr()
                as *mut c_char;
        }

        conf.realm = Some(val.to_string());
        info!(
            "⚙️ l402_realm = \"{}\" — one payment authorizes this whole location",
            val
        );
    }

    std::ptr::null_mut()
}

/// `l402_exempt_methods HEAD [GET ...];` — HTTP methods that skip the paywall for
/// this location. Stored uppercase; the access handler lets matching requests
/// through unpaywalled (e.g. an informational `HEAD` presence check).
///
/// # Safety
/// `cf` and `conf` are the valid, non-null pointers Nginx passes to
/// directive-parsing callbacks; `conf` points to this location's `ModuleConfig`.
/// `(*cf).args` holds at least one argument after the name because the directive
/// is declared `NGX_CONF_1MORE`.
pub unsafe extern "C" fn ngx_http_l402_exempt_methods_set(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    conf: *mut c_void,
) -> *mut c_char {
    unsafe {
        let conf = &mut *(conf as *mut ModuleConfig);
        let args_arr = &*(*cf).args;
        let args = args_arr.elts as *mut ngx_str_t;
        let mut methods = Vec::new();
        for i in 1..args_arr.nelts {
            let v = (*args.add(i))
                .to_str()
                .unwrap_or_default()
                .trim()
                .to_uppercase();
            if !v.is_empty() {
                methods.push(v);
            }
        }
        info!(
            "⚙️ l402_exempt_methods = {:?} — these methods skip the paywall here",
            methods
        );
        conf.exempt_methods = methods;
    }

    std::ptr::null_mut()
}

/// `l402_mcp on|off;` — price and bind each MCP tool call by its `Mcp-Name`
/// header. Needs `l402 on;` for the location, set there or inherited (checked
/// at merge).
///
/// # Safety
/// `cf` and `conf` are the valid, non-null pointers Nginx passes to
/// directive-parsing callbacks; `conf` points to this location's `ModuleConfig`.
pub unsafe extern "C" fn ngx_http_l402_mcp_set(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    conf: *mut c_void,
) -> *mut c_char {
    // SAFETY: `cf`, `conf`, and `(*cf).args` are guaranteed valid by Nginx
    // during config-parsing callbacks. `args.add(1)` is safe because
    // NGX_CONF_TAKE1 ensures exactly one argument is present.
    unsafe {
        let conf = &mut *(conf as *mut ModuleConfig);
        let args = (*(*cf).args).elts as *mut ngx_str_t;
        let val = (*args.add(1)).to_str().unwrap_or_default();
        if val.eq_ignore_ascii_case("on") {
            conf.mcp = Some(true);
            info!("⚙️ l402_mcp on — MCP tool calls are priced per tool");
        } else if val.eq_ignore_ascii_case("off") {
            conf.mcp = Some(false);
        } else {
            return conf_error(
                cf,
                &format!("l402_mcp: expected 'on' or 'off', got '{val}'"),
            );
        }
    }
    std::ptr::null_mut()
}

/// `l402_mcp_legacy on|off;` — also serve MCP clients older than the mirrored
/// headers (protocol revisions before 2026-07-28), by reading the method and
/// the tool from the request body.
///
/// # Safety
/// `cf` and `conf` are the valid, non-null pointers Nginx passes to
/// directive-parsing callbacks; `conf` points to this location's `ModuleConfig`.
pub unsafe extern "C" fn ngx_http_l402_mcp_legacy_set(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    conf: *mut c_void,
) -> *mut c_char {
    // SAFETY: as in `ngx_http_l402_mcp_set`; NGX_CONF_TAKE1 ensures exactly one
    // argument is present.
    unsafe {
        let conf = &mut *(conf as *mut ModuleConfig);
        let args = (*(*cf).args).elts as *mut ngx_str_t;
        let val = (*args.add(1)).to_str().unwrap_or_default();
        if val.eq_ignore_ascii_case("on") {
            conf.mcp_legacy = Some(true);
            info!("⚙️ l402_mcp_legacy on — older MCP clients are classified from the request body");
        } else if val.eq_ignore_ascii_case("off") {
            conf.mcp_legacy = Some(false);
        } else {
            return conf_error(
                cf,
                &format!("l402_mcp_legacy: expected 'on' or 'off', got '{val}'"),
            );
        }
    }
    std::ptr::null_mut()
}

/// `l402_x_lightning on|off;` — also offer each 402's invoice in BUD-07's
/// `X-Lightning` header, and take the preimage back in it. Needs `REDIS_URL`
/// (checked at merge).
///
/// # Safety
/// `cf` and `conf` are the valid, non-null pointers Nginx passes to
/// directive-parsing callbacks; `conf` points to this location's `ModuleConfig`.
pub unsafe extern "C" fn ngx_http_l402_x_lightning_set(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    conf: *mut c_void,
) -> *mut c_char {
    // SAFETY: as in `ngx_http_l402_mcp_set`; NGX_CONF_TAKE1 ensures exactly one
    // argument is present.
    unsafe {
        let conf = &mut *(conf as *mut ModuleConfig);
        let args = (*(*cf).args).elts as *mut ngx_str_t;
        let val = (*args.add(1)).to_str().unwrap_or_default();
        if val.eq_ignore_ascii_case("on") {
            conf.x_lightning = Some(true);
        } else if val.eq_ignore_ascii_case("off") {
            conf.x_lightning = Some(false);
        } else {
            return conf_error(
                cf,
                &format!("l402_x_lightning: expected 'on' or 'off', got '{val}'"),
            );
        }
    }
    std::ptr::null_mut()
}

/// `l402_mcp_upstream_validates on|off;` — the operator's declaration that the
/// upstream rejects a request whose `Mcp-Method` / `Mcp-Name` headers disagree
/// with its body. `l402_mcp on` needs it (checked at merge).
///
/// # Safety
/// `cf` and `conf` are the valid, non-null pointers Nginx passes to
/// directive-parsing callbacks; `conf` points to this location's `ModuleConfig`.
pub unsafe extern "C" fn ngx_http_l402_mcp_upstream_validates_set(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    conf: *mut c_void,
) -> *mut c_char {
    // SAFETY: as in `ngx_http_l402_mcp_set`; NGX_CONF_TAKE1 ensures exactly one
    // argument is present.
    unsafe {
        let conf = &mut *(conf as *mut ModuleConfig);
        let args = (*(*cf).args).elts as *mut ngx_str_t;
        let val = (*args.add(1)).to_str().unwrap_or_default();
        if val.eq_ignore_ascii_case("on") {
            conf.mcp_upstream_validates = Some(true);
        } else if val.eq_ignore_ascii_case("off") {
            conf.mcp_upstream_validates = Some(false);
        } else {
            return conf_error(
                cf,
                &format!("l402_mcp_upstream_validates: expected 'on' or 'off', got '{val}'"),
            );
        }
    }
    std::ptr::null_mut()
}

/// `l402_mcp_tool <name> <msat>|free;` — the price of one MCP tool, or `free`
/// to let its calls pass unpaid. The name is compared exactly with the decoded
/// `Mcp-Name` header.
///
/// # Safety
/// `cf` and `conf` are the valid, non-null pointers Nginx passes to
/// directive-parsing callbacks; `conf` points to this location's `ModuleConfig`.
pub unsafe extern "C" fn ngx_http_l402_mcp_tool_set(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    conf: *mut c_void,
) -> *mut c_char {
    // SAFETY: as above; NGX_CONF_TAKE2 ensures exactly two arguments.
    unsafe {
        let conf = &mut *(conf as *mut ModuleConfig);
        let args = (*(*cf).args).elts as *mut ngx_str_t;
        let name = (*args.add(1)).to_str().unwrap_or_default();
        let price = (*args.add(2)).to_str().unwrap_or_default();
        if name.is_empty() || name.chars().any(char::is_control) {
            return conf_error(
                cf,
                "l402_mcp_tool: the tool name must be non-empty with no control characters",
            );
        }
        if conf.mcp_tools.iter().any(|(n, _)| n == name) {
            return conf_error(cf, &format!("l402_mcp_tool: \"{name}\" is priced twice"));
        }
        let Some(price) = McpToolPrice::parse(price) else {
            return conf_error(
                cf,
                &format!(
                    "l402_mcp_tool: price for \"{name}\" must be a positive msat amount or \"free\""
                ),
            );
        };
        match price {
            McpToolPrice::Free => info!("⚙️ l402_mcp_tool {} is free", name),
            McpToolPrice::Msat(msat) => info!("⚙️ l402_mcp_tool {} = {} msat", name, msat),
        }
        conf.mcp_tools.push((name.to_string(), price));
    }
    std::ptr::null_mut()
}

/// `l402_mcp_charge tools/call [resources/read] [prompts/get];` — the MCP
/// methods that cost money here. Unset means `tools/call` only; every other
/// method passes free so clients can discover what is for sale.
///
/// # Safety
/// `cf` and `conf` are the valid, non-null pointers Nginx passes to
/// directive-parsing callbacks; `conf` points to this location's `ModuleConfig`.
pub unsafe extern "C" fn ngx_http_l402_mcp_charge_set(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    conf: *mut c_void,
) -> *mut c_char {
    // SAFETY: as above; NGX_CONF_1MORE ensures at least one argument.
    unsafe {
        let conf = &mut *(conf as *mut ModuleConfig);
        let args_arr = &*(*cf).args;
        let args = args_arr.elts as *mut ngx_str_t;
        let mut methods = Vec::new();
        for i in 1..args_arr.nelts {
            let m = (*args.add(i)).to_str().unwrap_or_default();
            // Only methods whose name the transport mirrors into `Mcp-Name`;
            // anything else could be charged but not priced or bound per name.
            if !ngx_l402_core::MCP_CHARGEABLE_METHODS.contains(&m) {
                return conf_error(
                    cf,
                    &format!(
                        "l402_mcp_charge: '{m}' is not one of {}",
                        ngx_l402_core::MCP_CHARGEABLE_METHODS.join(", ")
                    ),
                );
            }
            if !methods.iter().any(|x: &String| x == m) {
                methods.push(m.to_string());
            }
        }
        info!("⚙️ l402_mcp_charge = {:?}", methods);
        conf.mcp_charge = methods;
    }
    std::ptr::null_mut()
}

/// Returns the client address from the connection, falling back to
/// `"unknown"`.
///
/// This is deliberately the *socket* address and never `X-Real-IP` or
/// `X-Forwarded-For`. Those are set by the client unless a trusted proxy
/// overwrites them, so keying the invoice rate limiter on one would let anyone
/// mint a fresh bucket per request (`curl -H "X-Real-IP: $RANDOM"`) and bypass
/// the limit entirely.
///
/// Deployments behind a proxy get the real client address by configuring
/// nginx's own realip module, which rewrites `connection->addr_text` before the
/// access phase runs:
///
/// ```nginx
/// set_real_ip_from  10.0.0.0/8;   # your proxy, and only your proxy
/// real_ip_header    X-Real-IP;
/// ```
///
/// That keeps the trust decision in nginx, where the operator states which
/// proxies are trusted, rather than in a module that would have to guess.
fn get_client_ip(request: *mut ngx_http_request_t) -> String {
    // SAFETY: called only from `l402_access_handler_wrapper`, where `request`
    // is the pointer nginx passed to the access handler and is guaranteed
    // non-null and valid for the handler's lifetime.
    unsafe {
        if request.is_null() {
            return "unknown".to_string();
        }
        let conn = (*request).connection;
        if conn.is_null() {
            return "unknown".to_string();
        }
        let addr = (*conn).addr_text.to_str().unwrap_or_default();
        if addr.is_empty() {
            return "unknown".to_string();
        }
        addr.to_string()
    }
}

/// Warn once if this request looks proxied but realip did not rewrite the
/// connection address.
///
/// The signal: a forwarded-client header — `X-Real-IP`, or the leftmost entry
/// of `X-Forwarded-For` — that differs from `addr_text`. Either
/// `set_real_ip_from` is missing, or it does not list this peer, and in both
/// cases every client behind that proxy shares a single rate-limit bucket.
/// Without this the misconfiguration is invisible until users start hitting
/// limits they should not.
///
/// A client sending the header at a server with no proxy at all produces the
/// identical signal, and nothing here can tell the two apart, so the message
/// gives both readings rather than assuming the peer is a proxy.
///
/// # Safety
/// `request` must be the valid, non-null pointer nginx passes to the access
/// handler.
unsafe fn warn_if_proxy_header_ignored(request: *mut ngx_http_request_t, bucket_addr: &str) {
    static REPORTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if REPORTED.load(std::sync::atomic::Ordering::Relaxed) || request.is_null() {
        return;
    }

    // SAFETY: caller guarantees `request` is valid; either header may be null.
    let (name, header) = unsafe {
        let h = &(*request).headers_in;
        if !h.x_real_ip.is_null() {
            (
                "X-Real-IP",
                (*h.x_real_ip)
                    .value
                    .to_str()
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
            )
        } else if !h.x_forwarded_for.is_null() {
            // "client, proxy1, proxy2" — the leftmost entry is the origin, and
            // the one realip would have substituted.
            (
                "X-Forwarded-For",
                (*h.x_forwarded_for)
                    .value
                    .to_str()
                    .unwrap_or_default()
                    .split(',')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
            )
        } else {
            return;
        }
    };

    // Equal means realip already substituted it — correctly configured.
    if header.is_empty() || header == bucket_addr {
        return;
    }

    if !REPORTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        warn!(
            "⚠️ l402_invoice_rate_limit is bucketing by connection address {addr}, but this \
             request carried {name}: {hdr}. If {addr} is your proxy, configure \
             `set_real_ip_from {addr};` with `real_ip_header {name};` — otherwise every client \
             behind it shares one bucket. If nothing proxies to you, a client set that header \
             itself and this is safe to ignore; the header is never trusted directly, which is \
             why you are seeing this. Logged once per worker.",
            addr = bucket_addr,
            name = name,
            hdr = ngx_l402_core::escape_json(&header),
        );
    }
}

/// Fixed-window INCR+EXPIRE counter. Fails open if Redis is unavailable.
///
/// # Safety
/// `request` must be the valid, non-null pointer nginx passes to the access
/// handler.
unsafe fn check_invoice_rate_limit(
    request: *mut ngx_http_request_t,
    ip: &str,
    max_requests: u32,
    window_secs: u64,
) -> bool {
    let Some(pool) = redis_pool() else {
        warn!("Redis not configured - invoice rate limiting disabled");
        return true;
    };

    let Ok(mut conn) = pool.get() else {
        error!("Failed to get Redis connection for invoice rate limit check");
        return true;
    };

    // Counted per location, not per URL: a client can make up new URLs, and each
    // would start a fresh count. The server's name keeps two `location /` apart,
    // and the limit tells `location = /a` from `location /a`.
    // SAFETY: caller guarantees `request` is valid.
    let r = unsafe { &*request };
    let server = NgxHttpCoreModule::server_conf(r).map(|s| s.server_name.to_string());
    let location = NgxHttpCoreModule::location_conf(r).map(|l| l.name.to_string());
    let route = format!(
        "{} {}",
        server.unwrap_or_default(),
        location.unwrap_or_default()
    );
    let counted = format!("{route} {max_requests}/{window_secs}");
    let key = ngx_l402_core::invoice_rate_limit_key(ip, &counted);

    let count: u64 = match redis::Script::new(
        r#"
        local current = redis.call("INCR", KEYS[1])
        if current == 1 then
            redis.call("EXPIRE", KEYS[1], ARGV[1])
        end
        return current
        "#,
    )
    .key(&key)
    .arg(window_secs)
    .invoke(&mut conn)
    {
        Ok(c) => c,
        Err(e) => {
            error!("Failed to update invoice rate limit counter: {}", e);
            return true;
        }
    };

    let allowed = count <= max_requests as u64;
    if !allowed {
        warn!(
            "Invoice rate limit exceeded for IP={} location={} ({}/{})",
            ip, route, count, max_requests
        );
    }
    allowed
}

/// nginx directive handler for `l402_invoice_rate_limit`.
///
/// Accepted syntax (mirrors nginx's own `limit_req_zone` style):
///   `l402_invoice_rate_limit 5r/m;`   - 5 invoices per minute per IP per route
///   `l402_invoice_rate_limit 10r/h;`  - 10 per hour
///   `l402_invoice_rate_limit 2r/s;`   - 2 per second
///   `l402_invoice_rate_limit 5;`      - 5 per minute (shorthand)
///
/// # Safety
/// `cf` and `conf` are the pointers Nginx passes to directive-parsing
/// callbacks; both are null-checked defensively before use. When valid,
/// `conf` points to this location's `ModuleConfig`, and `(*cf).args` holds
/// exactly one argument because the directive is declared `NGX_CONF_TAKE1`.
pub unsafe extern "C" fn ngx_http_l402_invoice_rate_limit_set(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    conf: *mut c_void,
) -> *mut c_char {
    // SAFETY: `cf` and `conf` are non-null and valid for the duration of the
    // configuration phase. `conf` points to a `ModuleConfig` allocated by
    // `create_loc_conf`. `(*cf).args` element at index 1 is the directive's
    // single argument, guaranteed present by NGX_CONF_TAKE1.
    unsafe {
        if cf.is_null() || conf.is_null() {
            return c"l402_invoice_rate_limit: null configuration pointer".as_ptr() as *mut c_char;
        }
        let conf = &mut *(conf as *mut ModuleConfig);
        let val = (*((*(*cf).args).elts as *mut ngx_str_t).add(1))
            .to_str()
            .unwrap_or_default();
        match ngx_l402_core::parse_rate_limit(val) {
            Some((max_req, window_secs)) => {
                conf.invoice_rate_limit = Some((max_req, window_secs));
                info!(
                    "Set invoice rate limit: {} requests per {}s",
                    max_req, window_secs
                );
            }
            None => {
                error!("Invalid l402_invoice_rate_limit value: '{}'", val);
                return c"l402_invoice_rate_limit: expected e.g. '5r/m', '10r/h', '2r/s', or '5'"
                    .as_ptr() as *mut c_char;
            }
        }
    }
    std::ptr::null_mut()
}
/// Directive handler for `l402_auto_detect_payment on|off;`.
///
/// # Safety
/// `cf` and `conf` are the valid, non-null pointers Nginx passes to
/// directive-parsing callbacks; `conf` points to this location's
/// `ModuleConfig`. `(*cf).args` holds exactly one argument because the
/// directive is declared `NGX_CONF_TAKE1`.
pub unsafe extern "C" fn ngx_http_l402_auto_detect_payment_set(
    cf: *mut ngx_conf_t,
    _cmd: *mut ngx_command_t,
    conf: *mut c_void,
) -> *mut c_char {
    unsafe {
        let conf = &mut *(conf as *mut ModuleConfig);
        let args = (*(*cf).args).elts as *mut ngx_str_t;
        let val = (*args.add(1))
            .to_str()
            .unwrap_or_default()
            .trim()
            .to_lowercase();

        match val.as_str() {
            "on" | "true" | "1" | "yes" => {
                conf.auto_detect_payment = Some(true);
                info!("⚙️ Enabled L402 auto-detect payment for this location");
            }
            "off" | "false" | "0" | "no" => {
                conf.auto_detect_payment = Some(false);
                info!("⚙️ Disabled L402 auto-detect payment for this location");
            }
            _ => {
                error!(
                    "❌ Invalid auto_detect_payment configuration value: {}",
                    val
                );
                return std::ptr::null_mut();
            }
        }
    }
    std::ptr::null_mut()
}
