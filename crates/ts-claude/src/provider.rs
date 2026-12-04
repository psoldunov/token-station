//! Glues the pure logic in [`crate::state`] to real IO: HTTP, the `claude`
//! binary and local logs.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use ts_core::config::ClaudeConfig;
use ts_core::pricing::SharedPricing;
use ts_core::provider::{Ingest, IngestError, Provider, RefreshOutcome};
use ts_core::snapshot::{BreakdownRow, Credits, ProviderId, ProviderSnapshot, UsageWindow};
use ts_core::tokens::TokenLedger;

use crate::credentials::{Credentials, CredentialsError};
use crate::env::{self, ClaudeEnv};
use crate::labels;
use crate::logs::{self, LogScanState};
use crate::oauth_usage::{self, FetchOutcome};
use crate::saved::SavedLimits;
use crate::state::{self, Decision, LastOutcome, LimitsState, StateInputs};
use crate::statusline;
use crate::store::CredentialStore;

const AUTH_STATUS_TIMEOUT: Duration = Duration::from_secs(20);
const AUTH_STATUS_MIN_INTERVAL_SECS: i64 = 600;
const STATUSLINE_FRESH_SECS: i64 = 600;
const TOKEN_RETENTION_SECS: i64 = 8 * 86_400;
const FALLBACK_USER_AGENT: &str = "claude-code/2.1.283";

#[derive(Debug, Clone, Default)]
pub(crate) struct Observations {
    pub(crate) endpoint_windows: Vec<UsageWindow>,
    pub(crate) statusline_session: Option<UsageWindow>,
    pub(crate) statusline_weekly_all: Option<UsageWindow>,
    pub(crate) credits: Option<Credits>,
    pub(crate) breakdown: Vec<BreakdownRow>,
    pub(crate) plan: Option<String>,
    pub(crate) last_endpoint_success_at: Option<i64>,
}

impl Observations {
    /// Whether any window, from either source, is there to show.
    fn has_window_data(&self) -> bool {
        !self.endpoint_windows.is_empty()
            || self.statusline_session.is_some()
            || self.statusline_weekly_all.is_some()
    }
}

/// Where [`probe_io`] should look. Gathering it touches no disk, so it can be
/// built on a runtime thread and the reads done on a blocking one.
struct IoProbe {
    binary_found: bool,
    credentials: Arc<CredentialStore>,
    projects: Vec<PathBuf>,
}

/// Reads the facts [`IoCache`] holds from where `probe` points, judging the
/// sign-in's expiry at `now`. Blocking.
///
/// The credentials take one read, not a stat and then a read: on macOS the
/// sign-in is in the Keychain, where "is it there" is the same subprocess as
/// "what is it".
fn probe_io(probe: &IoProbe, now: i64) -> IoCache {
    let loaded = probe.credentials.load();
    IoCache {
        claude_binary_found: probe.binary_found,
        credentials_file_exists: !matches!(loaded, Err(CredentialsError::NotFound)),
        credentials_expired: loaded.as_ref().is_ok_and(|c| c.expired(now)),
        plan: loaded
            .as_ref()
            .ok()
            .map(|c| labels::plan_label(&c.rate_limit_tier, &c.subscription_type)),
        plan_fingerprint: loaded.ok().map(|c| c.plan_fingerprint()),
        projects_dir_exists: probe.projects.iter().any(|p| p.exists()),
    }
}

/// Filesystem/process facts `snapshot` needs but must never fetch itself.
/// Refreshed from `refresh_limits`/`refresh_tokens`; read as a plain cache.
#[derive(Debug, Clone, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "four independent filesystem probes, each observed separately; grouping them into an enum would lose the fact that any combination can hold at once"
)]
struct IoCache {
    claude_binary_found: bool,
    credentials_file_exists: bool,
    /// Whether the credentials on disk are expired, independent of whether
    /// we still have window data from another source.
    credentials_expired: bool,
    /// The plan label of the sign-in, when it could be read.
    plan: Option<String>,
    /// The plan of the sign-in, when it could be read.
    plan_fingerprint: Option<String>,
    projects_dir_exists: bool,
}

pub struct ClaudeProvider {
    config: ClaudeConfig,
    pricing: SharedPricing,
    env: ClaudeEnv,
    http: reqwest::Client,
    // Lock order when more than one is held at once: `limits`, then
    // `observations`, then `io_cache`. Never acquire them in a different
    // order, or two call paths taking them in opposite orders can deadlock.
    limits: RwLock<LimitsState>,
    observations: RwLock<Observations>,
    io_cache: RwLock<IoCache>,
    ledger: Mutex<TokenLedger>,
    /// Held across the whole blocking scan, so two scans cannot each start from a
    /// state with no offsets and re-read every transcript of the last eight days.
    scan_state: Arc<tokio::sync::Mutex<LogScanState>>,
    version_cache: Mutex<Option<String>>,
    /// Outer `Option`: whether the `PATH` walk has run. Inner: whether it
    /// found a binary. A successful lookup that found nothing must still be
    /// cached, so the two levels cannot be flattened.
    #[expect(
        clippy::option_option,
        reason = "outer level is `lookup performed`, inner is `binary found`; flattening would re-walk PATH on every miss"
    )]
    binary_cache: Mutex<Option<Option<PathBuf>>>,
    /// Where the sign-in is read from. Built once with the provider, because
    /// the reads of one refresh pass share its short-lived cache — and on
    /// macOS each uncached read is a `/usr/bin/security` subprocess.
    credentials: Arc<CredentialStore>,
}

/// Where this provider's sign-in is read from.
#[cfg(not(target_os = "macos"))]
fn build_store(config: &ClaudeConfig, env: &ClaudeEnv) -> CredentialStore {
    CredentialStore::file(credentials_file(config, env))
}

/// Where this provider's sign-in is read from: the login Keychain first, then
/// the file for a machine signed in before Claude Code moved to it.
#[cfg(target_os = "macos")]
fn build_store(config: &ClaudeConfig, env: &ClaudeEnv) -> CredentialStore {
    CredentialStore::keychain_then_file(
        crate::keychain::for_env(&config.config_dir, env),
        credentials_file(config, env),
    )
}

fn credentials_file(config: &ClaudeConfig, env: &ClaudeEnv) -> PathBuf {
    env::config_dir(&config.config_dir, env).join(".credentials.json")
}

impl ClaudeProvider {
    /// Provider using the real process environment (`HOME`, `CLAUDE_CONFIG_DIR`, `PATH`).
    pub fn new(config: ClaudeConfig, pricing: SharedPricing) -> Self {
        ClaudeProvider::with_env(config, pricing, ClaudeEnv::current())
    }

    /// Provider using an injected environment, for tests.
    pub fn with_env(config: ClaudeConfig, pricing: SharedPricing, env: ClaudeEnv) -> Self {
        let http = reqwest::Client::builder()
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let credentials = Arc::new(build_store(&config, &env));
        let provider = ClaudeProvider {
            config,
            pricing,
            env,
            http,
            limits: RwLock::new(LimitsState::default()),
            observations: RwLock::new(Observations::default()),
            io_cache: RwLock::new(IoCache::default()),
            ledger: Mutex::new(TokenLedger::new()),
            scan_state: Arc::new(tokio::sync::Mutex::new(LogScanState::default())),
            version_cache: Mutex::new(None),
            binary_cache: Mutex::new(None),
            credentials,
        };
        // Populate the IO cache once up front so a `snapshot()` taken before the
        // first `refresh_limits`/`refresh_tokens` tick still reflects reality
        // instead of the all-`false` default. This reads the disk, which is why
        // the daemon only ever builds providers on a blocking thread.
        let probe = IoProbe {
            binary_found: provider.claude_binary().is_some(),
            credentials: provider.credential_store(),
            projects: provider.projects_dir_candidates(),
        };
        provider.store_io_cache(probe_io(&probe, unix_now()));
        provider
    }

    fn config_dir(&self) -> PathBuf {
        env::config_dir(&self.config.config_dir, &self.env)
    }

    /// Where this provider's sign-in is read from.
    ///
    /// Built once and kept, so the reads one refresh pass makes share the
    /// store's short-lived cache instead of each going back to the source.
    fn credential_store(&self) -> Arc<CredentialStore> {
        Arc::clone(&self.credentials)
    }

    /// Read the sign-in off the runtime threads.
    ///
    /// It is a disk read on a home directory that may be on a network mount,
    /// and on macOS it is a subprocess; neither belongs on a runtime thread.
    async fn load_credentials(&self) -> Result<Credentials, CredentialsError> {
        self.read_credentials(false).await
    }

    /// As [`ClaudeProvider::load_credentials`], going back to the source.
    async fn reload_credentials(&self) -> Result<Credentials, CredentialsError> {
        self.read_credentials(true).await
    }

    async fn read_credentials(&self, fresh: bool) -> Result<Credentials, CredentialsError> {
        let store = self.credential_store();
        let read = move || {
            if fresh {
                store.load_fresh()
            } else {
                store.load()
            }
        };
        match tokio::task::spawn_blocking(read).await {
            Ok(result) => result,
            Err(error) => Err(CredentialsError::Unavailable(format!(
                "the credentials read did not run: {error}"
            ))),
        }
    }

    /// Both places transcripts can live, without asking the disk which exist.
    ///
    /// [`logs::scan`] skips a root that is not there, so there is nothing to gain
    /// from stat-ing them on an async thread first.
    fn projects_dir_candidates(&self) -> Vec<PathBuf> {
        vec![
            self.config_dir().join("projects"),
            self.env.home.join(".config/claude/projects"),
        ]
    }

    /// The `claude` binary, discovered once. Blocking: it walks `PATH`.
    fn claude_binary(&self) -> Option<PathBuf> {
        let mut cache = self
            .binary_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = cache.as_ref() {
            return cached.clone();
        }
        let found = env::find_claude_binary(&self.config.binary, &self.env);
        *cache = Some(found.clone());
        found
    }

    /// Same, off the runtime's threads: the first call walks `PATH`.
    async fn claude_binary_off_thread(&self) -> Option<PathBuf> {
        if let Some(cached) = self
            .binary_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            return cached;
        }
        let (setting, env) = (self.config.binary.clone(), self.env.clone());
        let found = tokio::task::spawn_blocking(move || env::find_claude_binary(&setting, &env))
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "the claude binary lookup did not run");
                None
            });
        *self
            .binary_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(found.clone());
        found
    }

    async fn user_agent(&self) -> String {
        if !self.config.user_agent.trim().is_empty() {
            return self.config.user_agent.clone();
        }
        {
            let cached = self
                .version_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(ua) = cached.as_ref() {
                return ua.clone();
            }
        }
        let ua = match self.detect_version().await {
            Some(v) => format!("claude-code/{v}"),
            None => FALLBACK_USER_AGENT.to_string(),
        };
        *self
            .version_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ua.clone());
        ua
    }

    /// A command running the discovered `claude`, with a `PATH` its own child
    /// processes can work with.
    ///
    /// A `claude` installed by a JavaScript package manager is a script that
    /// defers to an interpreter on `PATH`, and the daemon's own `PATH` is
    /// whatever started it — Finder's four entries on macOS, a systemd user
    /// service's on Linux. Inheriting that unchanged is how a CLI that
    /// discovery found perfectly well fails on its shebang line.
    fn command(&self, bin: &std::path::Path) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(bin);
        cmd.env(
            "PATH",
            ts_core::discovery::child_path_in(bin, &self.env.search),
        )
        .kill_on_drop(true);
        cmd
    }

    async fn detect_version(&self) -> Option<String> {
        let bin = self.claude_binary()?;
        let mut cmd = self.command(&bin);
        cmd.arg("--version");
        let output = tokio::time::timeout(AUTH_STATUS_TIMEOUT, cmd.output())
            .await
            .ok()?
            .ok()?;
        if !output.status.success() {
            return None;
        }
        String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .next()
            .map(str::to_string)
    }

    /// Run `claude auth status --json` as the only allowed refresh attempt;
    /// its stdout is never inspected (it may contain PII, and it carries no
    /// data we need beyond "did the CLI refresh its token").
    async fn run_auth_status(&self) {
        let Some(bin) = self.claude_binary() else {
            return;
        };
        let mut cmd = self.command(&bin);
        cmd.arg("auth").arg("status").arg("--json");
        let _ = tokio::time::timeout(AUTH_STATUS_TIMEOUT, cmd.output()).await;
    }

    fn should_check_auth_status(&self, now: i64) -> bool {
        let st = self
            .limits
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.last_auth_status_check
            .is_none_or(|t| now - t >= AUTH_STATUS_MIN_INTERVAL_SECS)
    }

    fn mark_auth_status_checked(&self, now: i64) {
        self.limits
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last_auth_status_check = Some(now);
    }

    /// Recompute the filesystem facts `snapshot` needs, on a blocking thread.
    ///
    /// Reading the credentials file and stat-ing the transcript directories is
    /// disk work on a home directory that may be on a network mount, and this is
    /// called from the two async refresh paths: it does not belong on a runtime
    /// thread. No lock is held while any of it happens — only the final
    /// assignment touches `io_cache`.
    async fn refresh_io_cache(&self, now: i64) {
        let binary = self.claude_binary_off_thread().await;
        let probe = IoProbe {
            binary_found: binary.is_some(),
            credentials: self.credential_store(),
            projects: self.projects_dir_candidates(),
        };
        match tokio::task::spawn_blocking(move || probe_io(&probe, now)).await {
            Ok(cache) => self.store_io_cache(cache),
            Err(error) => tracing::warn!(%error, "the claude IO probe did not run"),
        }
    }

    fn store_io_cache(&self, cache: IoCache) {
        self.follow_sign_in(cache.plan_fingerprint.clone());
        *self
            .io_cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = cache;
    }

    /// Drop everything held for a sign-in on another plan than `plan_fingerprint`.
    ///
    /// Its reading describes someone else's limits, and its backoff would hold
    /// off the new sign-in's first request for as long as it had left.
    fn follow_sign_in(&self, plan_fingerprint: Option<String>) {
        let Some(plan_fingerprint) = plan_fingerprint else {
            return;
        };
        // Lock order: `limits`, then `observations`.
        let mut limits = self
            .limits
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let held = limits.plan_fingerprint.as_deref();
        if state::plan_changed(held, Some(&plan_fingerprint)) {
            tracing::info!("the Claude sign-in is on another plan now; dropping the old reading");
            *self
                .observations
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Observations::default();
            *limits = limits.for_plan(plan_fingerprint);
        } else if held.is_none() {
            limits.plan_fingerprint = Some(plan_fingerprint);
        }
    }

    fn set_last_outcome(&self, outcome: LastOutcome) {
        self.limits
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last_outcome = outcome;
    }

    fn reset_backoff(&self) {
        let mut st = self
            .limits
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if st.backoff_current_secs > 0 {
            tracing::info!("claude oauth usage answered again after a rate limit");
        }
        st.backoff_until = None;
        st.backoff_current_secs = 0;
    }

    fn disable_endpoint(&self, message: String) {
        let mut st = self
            .limits
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.endpoint_disabled = true;
        st.disabled_message = Some(message);
    }

    fn apply_backoff(&self, retry_after_secs: Option<u64>, now: i64) {
        // Lock order: `limits`, then `observations`.
        let mut st = self
            .limits
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let has_window_data = self
            .observations
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .has_window_data();
        let (until, current) = state::backoff_after_rate_limit(
            st.backoff_current_secs,
            retry_after_secs,
            self.config.min_endpoint_interval_secs,
            has_window_data,
            now,
        );
        tracing::warn!(
            ?retry_after_secs,
            retry_in_secs = until - now,
            has_window_data,
            "claude oauth usage rate limited"
        );
        st.backoff_until = Some(until);
        st.backoff_current_secs = current;
    }

    fn store_parsed(&self, parsed: oauth_usage::ParsedUsage, creds: &Credentials, now: i64) {
        let mut obs = self
            .observations
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        obs.endpoint_windows = parsed.windows;
        obs.credits = parsed.credits;
        obs.breakdown = parsed.breakdown;
        obs.plan = Some(labels::plan_label(
            &creds.rate_limit_tier,
            &creds.subscription_type,
        ));
        obs.last_endpoint_success_at = Some(now);
    }

    async fn refresh_expired_credentials(&self, now: i64) -> Option<Credentials> {
        if self.should_check_auth_status(now) {
            self.run_auth_status().await;
            self.mark_auth_status_checked(now);
        }
        // Fresh: `claude auth status` is exactly the thing that may have
        // rewritten the sign-in, so a cached read here would hand back the
        // expired token it was called to replace.
        self.reload_credentials().await.ok()
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

const SIGN_IN_EXPIRED_MESSAGE: &str = "Sign-in expired. Open Claude Code to refresh it.";
const NOT_SIGNED_IN_MESSAGE: &str = "Not signed in to Claude Code. Run `claude` and log in.";
/// Shown when the sign-in is there and unreadable, which on macOS means a
/// Keychain this process cannot be shown — an SSH session, typically.
const UNREADABLE_SIGN_IN_MESSAGE: &str =
    "Cannot read the Claude Code sign-in. Open Token Station from the desktop session.";

#[async_trait]
impl Provider for ClaudeProvider {
    fn id(&self) -> ProviderId {
        ProviderId::Claude
    }

    async fn refresh_limits(&self, force: bool) -> RefreshOutcome {
        let now = unix_now();
        self.refresh_io_cache(now).await;
        // Check-and-record happens under one write lock so two concurrent
        // callers can never both observe `Proceed` for the same interval.
        let decision = {
            let mut st = self
                .limits
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state::decide(&mut st, &self.config, now, force)
        };
        match decision {
            Decision::Proceed => {}
            Decision::SoftSkip(msg) => return RefreshOutcome::Skipped(msg),
            Decision::Skip(msg) => {
                self.set_last_outcome(LastOutcome::Skipped(msg.clone()));
                return RefreshOutcome::Skipped(msg);
            }
        }

        let mut creds = match self.load_credentials().await {
            Ok(creds) => creds,
            // "Not signed in" and "signed in, and this process cannot see it"
            // send the user to two different places, so they are two different
            // messages — and two different states. A missing sign-in is
            // reported as skipped, which reads as "not signed in"; a sign-in
            // that is there and unreadable is a failure, which surfaces the
            // message and keeps showing older data as stale rather than
            // throwing it away.
            Err(CredentialsError::Unavailable(detail)) => {
                tracing::warn!(%detail, "cannot read the Claude Code sign-in");
                self.set_last_outcome(LastOutcome::Failed(UNREADABLE_SIGN_IN_MESSAGE.to_string()));
                return RefreshOutcome::Failed(UNREADABLE_SIGN_IN_MESSAGE.to_string());
            }
            Err(_) => {
                self.set_last_outcome(LastOutcome::Skipped(NOT_SIGNED_IN_MESSAGE.to_string()));
                return RefreshOutcome::Skipped(NOT_SIGNED_IN_MESSAGE.to_string());
            }
        };

        if creds.expired(now) {
            if let Some(refreshed) = self.refresh_expired_credentials(now).await {
                creds = refreshed;
            }
            if creds.expired(now) {
                self.set_last_outcome(LastOutcome::Skipped(SIGN_IN_EXPIRED_MESSAGE.to_string()));
                return RefreshOutcome::Skipped(SIGN_IN_EXPIRED_MESSAGE.to_string());
            }
        }

        let user_agent = self.user_agent().await;
        let outcome = oauth_usage::fetch(
            &self.http,
            &self.env.api_base_url,
            &creds.access_token,
            &user_agent,
            now,
        )
        .await;
        match outcome {
            FetchOutcome::Ok(body) => match oauth_usage::parse_usage(&body, now) {
                Ok(parsed) => {
                    self.store_parsed(parsed, &creds, now);
                    self.reset_backoff();
                    self.set_last_outcome(LastOutcome::Ok);
                    RefreshOutcome::Updated
                }
                Err(e) => {
                    let msg = format!("Claude usage response was unreadable: {e}");
                    self.set_last_outcome(LastOutcome::Failed(msg.clone()));
                    RefreshOutcome::Failed(msg)
                }
            },
            FetchOutcome::Unauthorized => {
                let _ = self.refresh_expired_credentials(now).await;
                self.set_last_outcome(LastOutcome::Skipped(SIGN_IN_EXPIRED_MESSAGE.to_string()));
                RefreshOutcome::Skipped(SIGN_IN_EXPIRED_MESSAGE.to_string())
            }
            FetchOutcome::Forbidden => {
                let msg = "Claude sign-in lacks the profile scope; using statusline data only."
                    .to_string();
                self.disable_endpoint(msg.clone());
                self.set_last_outcome(LastOutcome::Failed(msg.clone()));
                RefreshOutcome::Failed(msg)
            }
            FetchOutcome::RateLimited { retry_after_secs } => {
                self.apply_backoff(retry_after_secs, now);
                self.set_last_outcome(LastOutcome::RateLimited);
                RefreshOutcome::Failed(state::RATE_LIMITED_MESSAGE.to_string())
            }
            FetchOutcome::ServerError(code) => {
                tracing::warn!(status = code, "claude oauth usage request failed");
                let msg = format!("Claude usage endpoint returned HTTP {code}.");
                self.set_last_outcome(LastOutcome::Failed(msg.clone()));
                RefreshOutcome::Failed(msg)
            }
            FetchOutcome::Network(e) => {
                let msg = format!("Could not reach Claude's usage endpoint: {e}");
                self.set_last_outcome(LastOutcome::Failed(msg.clone()));
                RefreshOutcome::Failed(msg)
            }
        }
    }

    async fn refresh_tokens(&self) {
        let roots = self.projects_dir_candidates();
        let now = unix_now();
        self.refresh_io_cache(now).await;
        // The guard is taken here and moved into the blocking task, so the state
        // is held for the whole scan: taking it out and putting it back would let
        // a second scan start with no offsets, re-read eight days of transcripts,
        // and then overwrite whatever the first scan had recorded.
        let mut guard = Arc::clone(&self.scan_state).lock_owned().await;
        let events = tokio::task::spawn_blocking(move || logs::scan(&roots, &mut guard, now))
            .await
            .unwrap_or_default();

        if events.is_empty() {
            return;
        }
        let cutoff = now - TOKEN_RETENTION_SECS;
        let mut guard = self
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ledger = std::mem::take(&mut *guard);
        *guard = ledger.with_events(events).pruned(cutoff);
    }

    /// What to show for Claude at `now`, built from what the refreshes left
    /// behind, without any IO: `io` is refreshed by `refresh_limits` and
    /// `refresh_tokens`.
    ///
    /// The locks are taken in the fixed order the field comment on
    /// [`ClaudeProvider`] gives. The plan shows only with a reading, labelled
    /// from the sign-in as it is now when that could be read, so a reading
    /// saved under an older label does not bring the old name back.
    fn snapshot(&self, now: i64) -> ProviderSnapshot {
        let limits = self
            .limits
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let obs = self
            .observations
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let io = self
            .io_cache
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let windows = state::merge_windows(
            &obs.endpoint_windows,
            obs.statusline_session.as_ref(),
            obs.statusline_weekly_all.as_ref(),
            now,
        );
        let has_window_data = !windows.is_empty();
        let has_fresh_statusline = [
            obs.statusline_session.as_ref(),
            obs.statusline_weekly_all.as_ref(),
        ]
        .into_iter()
        .flatten()
        .map(|w| w.observed_at)
        .max()
        .is_some_and(|t| now - t < STATUSLINE_FRESH_SECS);
        let has_recent_endpoint_data = obs
            .last_endpoint_success_at
            .is_some_and(|t| now - t < state::RATE_LIMIT_GRACE_SECS);

        let credentials_expired_with_no_data =
            io.credentials_file_exists && !has_window_data && io.credentials_expired;

        let inputs = StateInputs {
            claude_binary_found: io.claude_binary_found,
            credentials_file_exists: io.credentials_file_exists,
            credentials_expired_with_no_data,
            last_outcome: limits.last_outcome.clone(),
            has_window_data,
            has_fresh_statusline,
            has_recent_endpoint_data,
            projects_dir_exists: io.projects_dir_exists,
        };
        let (provider_state, message) = state::provider_state(&inputs);

        let mut snap = ProviderSnapshot::empty(ProviderId::Claude, provider_state);
        snap.message = message;
        snap.plan = obs
            .plan
            .as_ref()
            .map(|held| io.plan.clone().unwrap_or_else(|| held.clone()));
        snap.windows = windows;
        snap.credits.clone_from(&obs.credits);
        snap.breakdown.clone_from(&obs.breakdown);
        snap.updated_at = obs.last_endpoint_success_at;

        let ledger = self
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !ledger.is_empty() {
            let now_dt = chrono::DateTime::from_timestamp(now, 0).unwrap_or_else(chrono::Utc::now);
            let pricing = self
                .pricing
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            snap.tokens = Some(ledger.report(now_dt, &chrono::Local, &pricing));
        }
        snap
    }

    fn next_limits_refresh(&self, now: i64, default_interval: Duration) -> Duration {
        let limits = self
            .limits
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let obs = self
            .observations
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let resets = obs.endpoint_windows.iter().filter_map(|w| w.resets_at);
        state::next_limits_refresh(
            &limits,
            self.config.min_endpoint_interval_secs,
            now,
            default_interval,
            resets,
        )
    }

    fn ingest(&self, payload: Ingest, now: i64) -> Result<(), IngestError> {
        let Ingest::ClaudeStatusline(json) = payload;
        match statusline::parse(&json, now) {
            Ok(Some(observation)) => {
                let mut obs = self
                    .observations
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(w) = observation.session {
                    obs.statusline_session = Some(w);
                }
                if let Some(w) = observation.weekly_all {
                    obs.statusline_weekly_all = Some(w);
                }
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(e) => Err(IngestError::Invalid(e)),
        }
    }

    fn saved_state(&self) -> Option<serde_json::Value> {
        // Lock order: `limits`, then `observations`.
        let limits = self
            .limits
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let obs = self
            .observations
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let saved = SavedLimits::capture(&limits, &obs);
        if saved.is_empty() {
            return None;
        }
        serde_json::to_value(saved)
            .inspect_err(|error| tracing::warn!(%error, "cannot serialise the Claude limits"))
            .ok()
    }

    fn restore_state(&self, saved: serde_json::Value, now: i64) {
        let Some(saved) = SavedLimits::restore(saved, now) else {
            return;
        };
        let mut limits = self
            .limits
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut obs = self
            .observations
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        saved.apply_to(&mut limits, &mut obs, now);
    }
}
