//! Who may use the desktop: whoever can log in as the user it runs as.
//!
//! The page opens on a greeter, and nothing behind it answers until the
//! greeter is passed: the socket upgrade and every endpoint but the login need
//! a session cookie, and only a password PAM accepts gets one. The server runs
//! as one user, and PAM can only check that user's password without root
//! anyway (`unix_chkpwd`), so any other name is refused before PAM is asked.
//!
//! Guessing is slowed twice over. Attempts are heard one at a time, and every
//! failure takes the same time, so a wrong name and a wrong password look
//! alike and a guesser cannot run them in parallel. Every third failure in a
//! row locks the greeter for longer: 30 seconds, a minute, five, then fifteen.
//!
//! The session cookie is `HttpOnly`, so no script on the page can read it, and
//! `SameSite=Strict`, which keeps other sites from having it attached. But a
//! site is not an origin: cookies ignore the port, so any other web app on
//! `127.0.0.1` is the same site and would get it. So `Origin`, which a browser
//! always sends on a socket upgrade or a POST and a page cannot forge, is
//! checked on everything, the login included: a request that has one must come
//! from the host it was addressed to.
//!
//! Sessions live in memory. Restarting the server restarts the desktop, and
//! logs everyone out with it.

use std::collections::HashSet;
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Form;
use axum::extract::{Request, State};
use axum::http::header::{COOKIE, HOST, ORIGIN, RETRY_AFTER, SET_COOKIE};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

/// The cookie a logged-in browser holds.
pub const COOKIE_NAME: &str = "webland_session";

/// The PAM service: a login, as at the console, so `nologin` and the account's
/// own rules apply.
const SERVICE: &str = "login";

/// How long every refused attempt takes, whatever refused it. Longer than PAM's
/// own failure delay, which is random and would otherwise show through.
const REFUSAL: Duration = Duration::from_secs(3);

/// Failures in a row before each lockout.
const STRIKES: u32 = 3;

/// The lockouts, in seconds, the last repeating. Capped so that whoever hammers
/// the greeter cannot keep the owner out for long either.
const LOCKOUTS: [u64; 4] = [30, 60, 300, 900];

/// Failures further apart than this start the count over.
const FORGET: Duration = Duration::from_secs(3600);

/// The desktop's user, its sessions, and the record of failed logins.
#[derive(Debug)]
pub struct Auth {
    user: String,
    sessions: Mutex<HashSet<String>>,
    /// Held for the whole of an attempt, which is what makes them one at a time.
    strikes: tokio::sync::Mutex<Strikes>,
}

impl Auth {
    /// For the user this process runs as.
    ///
    /// # Errors
    /// When that user has no name.
    pub fn new() -> std::io::Result<Self> {
        let user = users::get_current_username()
            .and_then(|name| name.into_string().ok())
            .ok_or_else(|| std::io::Error::other("the current user has no name"))?;
        Ok(Self {
            user,
            sessions: Mutex::default(),
            strikes: tokio::sync::Mutex::default(),
        })
    }

    /// The name the greeter takes.
    pub fn user(&self) -> &str {
        &self.user
    }

    /// A new session, and the id its cookie carries.
    pub(crate) fn open(&self) -> std::io::Result<String> {
        let mut bytes = [0u8; 32];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
        let id = bytes.iter().fold(String::new(), |mut hex, byte| {
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
            hex
        });
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.clone());
        Ok(id)
    }

    fn knows(&self, id: &str) -> bool {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(id)
    }
}

/// Failed logins in a row, and the lockout they have earned.
#[derive(Debug, Default)]
struct Strikes {
    failures: u32,
    last: Option<Instant>,
    locked_until: Option<Instant>,
}

impl Strikes {
    /// How long until an attempt is heard, if it has to wait.
    fn wait(&self, now: Instant) -> Option<Duration> {
        self.locked_until
            .map(|until| until.saturating_duration_since(now))
            .filter(|wait| !wait.is_zero())
    }

    fn failed(&mut self, now: Instant) {
        if self.last.is_some_and(|last| now - last > FORGET) {
            self.failures = 0;
        }
        self.failures += 1;
        self.last = Some(now);
        if self.failures.is_multiple_of(STRIKES) {
            let tier = (self.failures / STRIKES - 1) as usize;
            let seconds = LOCKOUTS[tier.min(LOCKOUTS.len() - 1)];
            self.locked_until = Some(now + Duration::from_secs(seconds));
        }
    }
}

/// What the greeter sends.
#[derive(serde::Deserialize)]
pub struct Login {
    username: String,
    password: String,
}

/// `POST /api/login`: a session cookie for the right password, `401` for a
/// wrong one, `429` with `Retry-After` while locked out.
pub async fn login(
    State(auth): State<Arc<Auth>>,
    headers: HeaderMap,
    Form(login): Form<Login>,
) -> Response {
    let mut strikes = auth.strikes.lock().await;
    let started = Instant::now();
    if let Some(wait) = strikes.wait(started) {
        return locked(wait);
    }
    let passed = login.username == auth.user
        && tokio::task::spawn_blocking(move || check(&login.username, &login.password))
            .await
            .unwrap_or(false);
    if !passed {
        tokio::time::sleep_until((started + REFUSAL).into()).await;
        let now = Instant::now();
        strikes.failed(now);
        tracing::warn!(failures = strikes.failures, "greeter: login refused");
        return strikes
            .wait(now)
            .map_or_else(|| StatusCode::UNAUTHORIZED.into_response(), locked);
    }
    *strikes = Strikes::default();
    drop(strikes);

    let Ok(id) = auth.open() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    tracing::info!("greeter: logged in");
    let secure = headers
        .get(ORIGIN)
        .is_some_and(|origin| origin.as_bytes().starts_with(b"https://"));
    let cookie = format!(
        "{COOKIE_NAME}={id}; Path=/; HttpOnly; SameSite=Strict{}",
        if secure { "; Secure" } else { "" }
    );
    (StatusCode::NO_CONTENT, [(SET_COOKIE, cookie)]).into_response()
}

/// Whether PAM takes this password for this user. Blocking: PAM's failure delay
/// is a sleep.
fn check(user: &str, password: &str) -> bool {
    let Ok(mut pam) = pam::Authenticator::with_password(SERVICE) else {
        tracing::error!(service = SERVICE, "could not start PAM");
        return false;
    };
    pam.get_handler().set_credentials(user, password);
    pam.authenticate().is_ok()
}

fn locked(wait: Duration) -> Response {
    let seconds = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(RETRY_AFTER, seconds.to_string())],
    )
        .into_response()
}

/// Middleware: pass the request on if it carries a session, refuse it if not.
pub async fn require(State(auth): State<Arc<Auth>>, request: Request, next: Next) -> Response {
    if presented(&request).is_some_and(|id| auth.knows(id)) {
        next.run(request).await
    } else {
        StatusCode::UNAUTHORIZED.into_response()
    }
}

/// Middleware: refuse a request made by a page on another origin.
pub async fn same_origin_only(request: Request, next: Next) -> Response {
    if same_origin(request.headers()) {
        next.run(request).await
    } else {
        StatusCode::FORBIDDEN.into_response()
    }
}

/// Whether the page that made the request is on the host it was sent to.
///
/// No `Origin` is not a browser page, and the session alone decides. Behind a
/// proxy the host the browser addressed is `X-Forwarded-Host` (trunk's proxy
/// rewrites `Host`); a page cannot set either.
fn same_origin(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(ORIGIN).and_then(|value| value.to_str().ok()) else {
        return true;
    };
    let addressed = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(HOST))
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .map(str::trim);
    // `null` (a sandboxed or opaque origin) has no host, and never matches.
    let from = origin.split_once("://").map(|(_, host)| host);
    from.is_some() && from == addressed
}

/// The session id in the request's cookies, if there is one.
fn presented(request: &Request) -> Option<&str> {
    request
        .headers()
        .get_all(COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|pair| pair.trim().strip_prefix(COOKIE_NAME)?.strip_prefix('='))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{Strikes, same_origin};
    use axum::http::HeaderMap;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, value.parse().unwrap());
        }
        map
    }

    #[test]
    fn origin_must_be_the_addressed_host() {
        // The page itself, through trunk's proxy and straight to the backend.
        assert!(same_origin(&headers(&[
            ("origin", "http://127.0.0.1:3030"),
            ("host", "127.0.0.1"),
            ("x-forwarded-host", "127.0.0.1:3030"),
        ])));
        assert!(same_origin(&headers(&[
            ("origin", "http://127.0.0.1:9001"),
            ("host", "127.0.0.1:9001"),
        ])));
        // Not a browser page: the session decides.
        assert!(same_origin(&headers(&[("host", "127.0.0.1:9001")])));
        // Another site, including another name for the same machine.
        assert!(!same_origin(&headers(&[
            ("origin", "http://localhost:3030"),
            ("x-forwarded-host", "127.0.0.1:3030"),
        ])));
        assert!(!same_origin(&headers(&[
            ("origin", "https://evil.example"),
            ("host", "127.0.0.1:9001"),
        ])));
        assert!(!same_origin(&headers(&[
            ("origin", "null"),
            ("host", "127.0.0.1:9001"),
        ])));
    }

    /// Every third failure locks, each lockout longer up to the cap, and a
    /// failure long after the last starts the count over.
    #[test]
    fn lockouts_grow_and_are_forgotten() {
        let start = Instant::now();
        let mut strikes = Strikes::default();
        let mut lockouts = Vec::new();
        for n in 1..=18 {
            let now = start + Duration::from_secs(n);
            strikes.failed(now);
            lockouts.push(strikes.wait(now).map(|wait| wait.as_secs()));
            strikes.locked_until = None;
        }
        #[rustfmt::skip]
        assert_eq!(lockouts, [
            None, None, Some(30), None, None, Some(60), None, None, Some(300),
            None, None, Some(900), None, None, Some(900), None, None, Some(900),
        ]);

        let later = start + Duration::from_secs(18) + super::FORGET + Duration::from_secs(1);
        strikes.failed(later);
        assert_eq!(strikes.failures, 1);
        assert_eq!(strikes.wait(later), None);
    }
}
