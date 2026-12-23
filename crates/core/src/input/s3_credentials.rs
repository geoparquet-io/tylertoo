//! The AWS SDK credential chain as an `object_store` credential provider,
//! cached per store (#954).
//!
//! `object_store` asks for a credential on every request, and the SDK's chain
//! contacts its source (ECS, IMDS, STS, SSO) on every call: only the SDK's own
//! service clients cache. The SDK's `ExpiringCache` is not used, because it
//! drops the held value before a reload and never backs off.

use std::error::Error;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use aws_config::imds::client::error::{ImdsError, TokenError};
use aws_credential_types::provider::error::CredentialsError;
use aws_credential_types::provider::{ProvideCredentials, SharedCredentialsProvider};
use aws_credential_types::Credentials;
use aws_smithy_runtime_api::client::orchestrator::HttpResponse;
use aws_smithy_runtime_api::client::result::SdkError;
use object_store::aws::AwsCredential;
use object_store::CredentialProvider;

/// Credentials reload this long before they expire, or in the last tenth of
/// their life if that is shorter.
const MAX_REFRESH_WINDOW: Duration = Duration::from_secs(60);
/// Reload interval for credentials without an expiry (the SDK's own default).
const NO_EXPIRY_REFRESH: Duration = Duration::from_secs(15 * 60);
/// Wait after a failed load, doubled per further failure up to the maximum.
const MIN_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Serves a store's requests from one held credential, reloaded by one caller
/// at a time.
// shortcut: other requests wait while one reloads, even if the held credential
// is still valid; reload in the background if a slow source stalls downloads.
#[derive(Debug)]
pub(super) struct CachedCredentials {
    provider: SharedCredentialsProvider,
    state: tokio::sync::Mutex<State>,
}

#[derive(Debug)]
struct State {
    held: Option<(Arc<AwsCredential>, Option<SystemTime>)>,
    /// Before this, requests are answered without calling the provider.
    next_load: SystemTime,
    backoff: Duration,
    /// Why the last load failed.
    error: String,
}

impl CachedCredentials {
    /// Cache `provider`, starting from credentials it has already returned.
    pub(super) fn new(provider: SharedCredentialsProvider, first: &Credentials) -> Self {
        Self::new_at(provider, first, SystemTime::now())
    }

    fn new_at(provider: SharedCredentialsProvider, first: &Credentials, now: SystemTime) -> Self {
        let mut state = State {
            held: None,
            next_load: now,
            backoff: MIN_BACKOFF,
            error: String::new(),
        };
        state.settle(Ok(first), now);
        Self {
            provider,
            state: tokio::sync::Mutex::new(state),
        }
    }

    /// [`CredentialProvider::get_credential`] with the clock injected.
    async fn credential_at(
        &self,
        clock: impl Fn() -> SystemTime + Send + Sync,
    ) -> object_store::Result<Arc<AwsCredential>> {
        let mut state = self.state.lock().await;
        let mut warning = None;
        let mut now = clock();
        if now >= state.next_load {
            let loaded = self.provider.provide_credentials().await;
            now = clock();
            state.settle(loaded.as_ref().map_err(|e| error_chain(e)), now);
            if loaded.is_err() && state.valid(now).is_some() {
                warning = Some(state.error.clone());
            }
        }
        let answer = state
            .valid(now)
            .cloned()
            .ok_or_else(|| object_store::Error::Generic {
                store: "S3",
                source: format!("cannot load AWS credentials: {}", state.error).into(),
            });
        // Log unlocked: a logger (Python's) could re-enter a conversion.
        drop(state);
        if let Some(error) = warning {
            log::warn!(
                "cannot refresh AWS credentials ({error}); \
                 using the current ones until they expire"
            );
        }
        answer
    }
}

fn credential(c: &Credentials) -> Arc<AwsCredential> {
    Arc::new(AwsCredential {
        key_id: c.access_key_id().to_string(),
        secret_key: c.secret_access_key().to_string(),
        token: c.session_token().map(str::to_string),
    })
}

impl State {
    /// The held credential, unless it has expired.
    fn valid(&self, now: SystemTime) -> Option<&Arc<AwsCredential>> {
        let (credential, expiry) = self.held.as_ref()?;
        expiry.is_none_or(|e| e > now).then_some(credential)
    }

    /// Record a finished load and schedule the next one.
    fn settle(&mut self, loaded: Result<&Credentials, String>, now: SystemTime) {
        let error = match loaded {
            Ok(c) if c.expiry().is_none_or(|e| e > now) => {
                self.next_load = match c.expiry() {
                    Some(expiry) => {
                        let left = expiry.duration_since(now).unwrap_or_default();
                        expiry - (left / 10).min(MAX_REFRESH_WINDOW)
                    }
                    None => now + NO_EXPIRY_REFRESH,
                };
                self.backoff = MIN_BACKOFF;
                self.held = Some((credential(c), c.expiry()));
                return;
            }
            // The SDK's EC2 provider answers like this when the metadata
            // service is down. Signing with them would only turn that into a
            // misleading S3 error, so it counts as a failed load.
            Ok(_) => "the provider returned expired credentials, so its source \
                      (such as the EC2 metadata service) may be unavailable"
                .to_string(),
            Err(error) => error,
        };
        self.error = error;
        self.next_load = now + self.backoff;
        // One more try the moment the held credential dies, before any
        // request has to fail.
        if let Some((_, Some(expiry))) = self.held.as_ref().filter(|_| self.valid(now).is_some()) {
            self.next_load = self.next_load.min(*expiry);
        }
        self.backoff = (self.backoff * 2).min(MAX_BACKOFF);
    }
}

#[async_trait::async_trait]
impl CredentialProvider for CachedCredentials {
    type Credential = AwsCredential;

    async fn get_credential(&self) -> object_store::Result<Arc<AwsCredential>> {
        self.credential_at(SystemTime::now).await
    }
}

/// Whether loading failed because no credentials are configured, rather than
/// because their source failed.
///
/// Besides the chain's own answer, that is an EC2 metadata address that
/// refuses a token: Azure and GCP machines (so hosted CI runners) answer there
/// too. A throttled or failing metadata service is a failure. Only the
/// immediate source counts, so a profile that names EC2 as its credential
/// source reports any answer without a token.
pub(super) fn not_configured(error: &CredentialsError) -> bool {
    if matches!(error, CredentialsError::CredentialsNotLoaded(_)) {
        return true;
    }
    let Some(imds @ ImdsError::FailedToLoadToken(_)) =
        error.source().and_then(|e| e.downcast_ref())
    else {
        return false;
    };
    imds.source()
        .and_then(|e| e.downcast_ref::<SdkError<TokenError, HttpResponse>>())
        .and_then(SdkError::raw_response)
        .is_some_and(|r| r.status().as_u16() != 429 && !r.status().is_server_error())
}

/// An error and its causes. The SDK's errors name only themselves in
/// `Display`, and its `DisplayErrorContext` dumps `Debug` (raw responses).
pub(super) fn error_chain(error: &dyn Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text = format!("{text}: {cause}");
        source = cause.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use aws_credential_types::credential_fn::provide_credentials_fn;
    use proptest::prelude::*;

    use super::*;

    const EPOCH: SystemTime = SystemTime::UNIX_EPOCH;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// Stands for "no expiry" in the fake's records.
    fn never() -> SystemTime {
        EPOCH + secs(u64::from(u32::MAX))
    }

    #[derive(Debug, Clone, Copy)]
    enum Answer {
        /// Credentials with this many seconds to live; negative is expired.
        Expires(i64),
        NeverExpires,
        Fails,
    }

    /// A provider on a fake clock, which each load moves by `load_time`.
    #[derive(Debug)]
    struct Fake {
        now: SystemTime,
        answer: Answer,
        load_time: Duration,
        /// Every load: when it ended, and the expiry of the credential it
        /// returned if that was still valid.
        loads: Vec<(SystemTime, Option<SystemTime>)>,
        /// Expiry of every credential handed out, by its number (= key id).
        issued: Vec<SystemTime>,
    }

    impl Fake {
        fn answer(&mut self) -> Result<Credentials, CredentialsError> {
            self.now += self.load_time;
            let expiry = match self.answer {
                Answer::Fails => None,
                Answer::NeverExpires => Some(never()),
                Answer::Expires(s) if s < 0 => Some(self.now - secs(s.unsigned_abs())),
                Answer::Expires(s) => Some(self.now + secs(s.unsigned_abs())),
            };
            let live = expiry.filter(|e| *e > self.now);
            self.loads.push((self.now, live));
            let Some(expiry) = expiry else {
                return Err(CredentialsError::provider_error("throttled: 429"));
            };
            self.issued.push(expiry);
            let id = (self.issued.len() - 1).to_string();
            let expiry = Some(expiry).filter(|e| *e != never());
            Ok(Credentials::new(id, "secret", None, expiry, "fake"))
        }
    }

    /// A cache over a fake provider whose first credentials live `life` s.
    fn cache(life: i64) -> (Arc<Mutex<Fake>>, CachedCredentials) {
        let mut fake = Fake {
            now: EPOCH + secs(1_000_000),
            answer: Answer::Expires(life),
            load_time: Duration::ZERO,
            loads: Vec::new(),
            issued: Vec::new(),
        };
        let first = fake.answer().unwrap();
        let now = fake.now;
        let fake = Arc::new(Mutex::new(fake));
        let provider = {
            let fake = Arc::clone(&fake);
            provide_credentials_fn(move || {
                let fake = Arc::clone(&fake);
                async move {
                    // Let other callers reach the cache mid-load.
                    tokio::task::yield_now().await;
                    fake.lock().unwrap().answer()
                }
            })
        };
        let cache =
            CachedCredentials::new_at(SharedCredentialsProvider::new(provider), &first, now);
        (fake, cache)
    }

    fn block_on<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(future)
    }

    /// The key id (number of the issued credential) one request gets.
    async fn request(fake: &Arc<Mutex<Fake>>, cache: &CachedCredentials) -> Result<usize, String> {
        cache
            .credential_at(|| fake.lock().unwrap().now)
            .await
            .map(|c| c.key_id.parse().unwrap())
            .map_err(|e| e.to_string())
    }

    #[test]
    fn concurrent_requests_share_one_load_and_one_refresh() {
        let (fake, cache) = cache(3600);
        block_on(async {
            let burst = || futures_util::future::join_all((0..64).map(|_| request(&fake, &cache)));
            for got in burst().await {
                assert_eq!(got, Ok(0));
            }
            assert_eq!(
                fake.lock().unwrap().loads.len(),
                1,
                "the probe is the only load"
            );

            // An hour's credentials reload in their last minute.
            fake.lock().unwrap().now += secs(3541);
            for got in burst().await {
                assert_eq!(got, Ok(1));
            }
            assert_eq!(
                fake.lock().unwrap().loads.len(),
                2,
                "one caller refreshes for all"
            );
        });
    }

    #[test]
    fn a_failed_refresh_serves_held_credentials_until_they_expire() {
        let (fake, cache) = cache(3600);
        block_on(async {
            {
                let mut fake = fake.lock().unwrap();
                fake.now += secs(3541);
                fake.answer = Answer::Fails;
            }
            for _ in 0..64 {
                assert_eq!(request(&fake, &cache).await, Ok(0));
            }
            assert_eq!(fake.lock().unwrap().loads.len(), 2, "failures back off");

            fake.lock().unwrap().now += secs(60);
            let burst = futures_util::future::join_all((0..64).map(|_| request(&fake, &cache)));
            for got in burst.await {
                let error = got.unwrap_err();
                assert!(error.contains("throttled: 429"), "names the cause: {error}");
            }
            assert_eq!(fake.lock().unwrap().loads.len(), 3, "no retry storm");

            // The source recovers, and so does the store.
            fake.lock().unwrap().answer = Answer::Expires(3600);
            fake.lock().unwrap().now += MAX_BACKOFF;
            assert_eq!(request(&fake, &cache).await, Ok(1));
        });
    }

    fn answers() -> impl Strategy<Value = Answer> {
        prop_oneof![
            3 => (-100i64..4000).prop_map(Answer::Expires),
            1 => Just(Answer::NeverExpires),
            3 => Just(Answer::Fails),
        ]
    }

    /// Mostly request bursts, sometimes a jump past a refresh or an expiry.
    fn waits() -> impl Strategy<Value = Duration> {
        prop_oneof![
            4 => (0u64..3_000).prop_map(Duration::from_millis),
            1 => (0u64..4_000).prop_map(Duration::from_secs),
        ]
    }

    proptest! {
        /// Whatever the provider answers and whenever requests come: no
        /// request gets an expired credential, none fails while a valid one is
        /// held, and the provider is called only when it is due.
        #[test]
        fn requests_never_see_expired_credentials_or_storm_the_provider(
            life in -100i64..4000,
            steps in proptest::collection::vec((waits(), answers(), 0u64..5), 1..120),
        ) {
            let (fake, cache) = cache(life);
            block_on(async {
                for (wait, answer, load_time) in steps {
                    let (before, asked) = {
                        let mut fake = fake.lock().unwrap();
                        fake.now += wait;
                        fake.answer = answer;
                        fake.load_time = secs(load_time);
                        (fake.loads.clone(), fake.now)
                    };
                    let got = request(&fake, &cache).await;
                    let fake = fake.lock().unwrap();
                    let newest = |loads: &[(SystemTime, Option<SystemTime>)]| {
                        loads.iter().rev().find_map(|(_, live)| *live)
                    };

                    match got {
                        Ok(id) => prop_assert!(fake.issued[id] > fake.now, "expired credential"),
                        Err(e) => prop_assert!(
                            newest(&fake.loads).is_none_or(|e| e <= fake.now),
                            "failed while holding a valid credential: {e}"
                        ),
                    }

                    prop_assert!(fake.loads.len() <= before.len() + 1, "one load per request");
                    if fake.loads.len() == before.len() {
                        continue;
                    }
                    let (last_end, last_live) = *before.last().unwrap();
                    let due = match last_live {
                        Some(e) if e == never() => asked >= last_end + NO_EXPIRY_REFRESH,
                        Some(e) => asked + MAX_REFRESH_WINDOW >= e,
                        // After a failure: backed off, or the credential held
                        // through it has just expired.
                        None => {
                            asked >= last_end + MIN_BACKOFF
                                || newest(&before).is_some_and(|e| last_end < e && e <= asked)
                        }
                    };
                    prop_assert!(due, "the provider was called before it was due");
                }
                Ok(())
            })?;
        }
    }
}
