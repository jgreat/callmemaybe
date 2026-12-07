//! Google sign-in for the dashboard: OpenID Connect, authorization code flow
//! with PKCE.
//!
//! `/ui/auth/login` sends the browser to Google with a random state, nonce and
//! PKCE challenge, which are kept in a short-lived signed cookie.
//! `/ui/auth/callback` exchanges the code for an ID token directly with
//! Google's token endpoint, checks the token's claims, and sets a signed
//! session cookie naming the email address. The ID token comes straight from
//! Google over TLS, so its signature doesn't need checking (OpenID Connect Core
//! 3.1.3.7, step 6).
//!
//! Cookies are signed with HMAC-SHA256 under a key made at startup, so a
//! restart signs everyone out.

use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use axum::http::{header::COOKIE, HeaderMap};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use hmac::{Hmac, KeyInit, Mac};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::config::{Config, GoogleConfig};

pub const LOGIN_PATH: &str = "/ui/auth/login";
pub const CALLBACK_PATH: &str = "/ui/auth/callback";
pub const SIGNED_OUT_PATH: &str = "/ui/auth/signed-out";
const SESSION_COOKIE: &str = "cmm_session";
const LOGIN_COOKIE: &str = "cmm_login";
/// How long someone has to finish signing in at Google.
const LOGIN_SECS: i64 = 600;

pub struct GoogleLogin {
    cfg: GoogleConfig,
    redirect_uri: String,
    /// Mark cookies `Secure` (the dashboard is served over HTTPS).
    secure: bool,
    key: [u8; 32],
    http: reqwest::Client,
}

/// The query string Google redirects back with.
#[derive(Debug, Deserialize)]
pub struct CallbackQuery {
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    /// Set instead of `code` if the user cancelled or Google refused.
    #[serde(default)]
    pub error: Option<String>,
}

/// Why a sign-in was refused.
#[derive(Debug)]
pub enum LoginError {
    /// The sign-in attempt is missing, expired or doesn't match, e.g. an old
    /// tab or a forged callback. Starting again fixes it.
    BadState,
    /// Google returned an error, e.g. the user cancelled.
    Denied(String),
    /// Signed in, but with an account that isn't allowed. Holds the email,
    /// if there is a verified one.
    NotAllowed(Option<String>),
    /// Talking to Google failed, or it sent something unexpected.
    Failed(anyhow::Error),
}

#[derive(Debug, Deserialize)]
struct Claims {
    iss: String,
    aud: String,
    exp: i64,
    #[serde(default)]
    nonce: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    email_verified: bool,
    /// The Google Workspace domain; absent for personal accounts.
    #[serde(default)]
    hd: Option<String>,
}

fn random_token() -> Result<String> {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).map_err(|e| anyhow!("getting random bytes: {e}"))?;
    Ok(B64.encode(b))
}

/// The value of cookie `name`, if the request has it.
fn read_cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| c.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v)
}

/// The claims of a JWT, without checking its signature.
fn decode_claims(token: &str) -> Result<Claims> {
    let payload = token
        .split('.')
        .nth(1)
        .context("the ID token isn't a JWT")?;
    let bytes = B64
        .decode(payload.trim_end_matches('='))
        .context("decoding the ID token")?;
    serde_json::from_slice(&bytes).context("reading the ID token's claims")
}

impl GoogleLogin {
    /// `None` unless `dashboard.google` is set.
    pub fn new(cfg: &Config) -> Result<Option<Self>> {
        let Some(g) = &cfg.dashboard.google else {
            return Ok(None);
        };
        let base = cfg.dashboard.base_url(&cfg.server);
        let mut key = [0u8; 32];
        getrandom::fill(&mut key).map_err(|e| anyhow!("making the session key: {e}"))?;
        Ok(Some(Self {
            cfg: g.clone(),
            redirect_uri: format!("{base}{CALLBACK_PATH}"),
            secure: base.starts_with("https://"),
            key,
            // No redirects: only the token_url that was checked (https) may
            // answer, since the ID token's claims are trusted for coming
            // straight from it, and the request carries the client secret.
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
        }))
    }

    pub fn domains(&self) -> &[String] {
        &self.cfg.domains
    }

    /// The signature of `data` for cookie `name`. The name is signed too, so
    /// a value made for one cookie (e.g. the sign-in attempt, which anyone
    /// can get) is never accepted as another (the session).
    fn mac(&self, name: &str, data: &str) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.key).expect("HMAC takes any key");
        mac.update(name.as_bytes());
        mac.update(b"\0");
        mac.update(data.as_bytes());
        B64.encode(mac.finalize().into_bytes())
    }

    /// `payload`, encoded and signed for cookie `name`.
    fn seal(&self, name: &str, payload: &str) -> String {
        let data = B64.encode(payload);
        let sig = self.mac(name, &data);
        format!("{data}.{sig}")
    }

    /// The payload of a cookie `name` made by [`Self::seal`], if the
    /// signature is ours and for that cookie.
    fn open(&self, name: &str, value: &str) -> Option<String> {
        let (data, sig) = value.split_once('.')?;
        let ok: bool = self.mac(name, data).as_bytes().ct_eq(sig.as_bytes()).into();
        if !ok {
            return None;
        }
        String::from_utf8(B64.decode(data).ok()?).ok()
    }

    /// A signed payload that starts with an expiry (`<unix secs>|...`); the
    /// rest, if it hasn't expired.
    fn open_unexpired(&self, name: &str, value: &str, now: i64) -> Option<String> {
        let payload = self.open(name, value)?;
        let (exp, rest) = payload.split_once('|')?;
        (exp.parse::<i64>().ok()? > now).then(|| rest.to_string())
    }

    fn cookie(&self, name: &str, value: &str, path: &str, max_age: i64) -> String {
        let secure = if self.secure { "; Secure" } else { "" };
        format!("{name}={value}; Path={path}; Max-Age={max_age}; HttpOnly; SameSite=Lax{secure}")
    }

    /// Start signing in: where to send the browser, and the cookie that
    /// remembers this attempt.
    pub fn start(&self, now: i64) -> Result<(String, String)> {
        let state = random_token()?;
        let nonce = random_token()?;
        let verifier = random_token()?;
        let challenge = B64.encode(Sha256::digest(verifier.as_bytes()));
        let mut params = vec![
            ("client_id", self.cfg.client_id.as_str()),
            ("redirect_uri", &self.redirect_uri),
            ("response_type", "code"),
            ("scope", "openid email"),
            ("state", &state),
            ("nonce", &nonce),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("prompt", "select_account"),
        ];
        // A hint for Google's account chooser; the domain is checked below.
        if let [only] = self.cfg.domains.as_slice() {
            params.push(("hd", only));
        }
        let url = format!(
            "{}?{}",
            self.cfg.auth_url,
            serde_urlencoded::to_string(params)?
        );
        let pending = self.seal(
            LOGIN_COOKIE,
            &format!("{}|{state}|{nonce}|{verifier}", now + LOGIN_SECS),
        );
        Ok((
            url,
            self.cookie(LOGIN_COOKIE, &pending, "/ui/auth", LOGIN_SECS),
        ))
    }

    /// Finish signing in. Returns the signed-in email address.
    pub async fn finish(
        &self,
        headers: &HeaderMap,
        q: &CallbackQuery,
        now: i64,
    ) -> Result<String, LoginError> {
        let pending = read_cookie(headers, LOGIN_COOKIE)
            .and_then(|v| self.open_unexpired(LOGIN_COOKIE, v, now))
            .ok_or(LoginError::BadState)?;
        let mut parts = pending.splitn(3, '|');
        let (Some(state), Some(nonce), Some(verifier)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(LoginError::BadState);
        };
        let state_ok: bool = q
            .state
            .as_deref()
            .is_some_and(|s| s.as_bytes().ct_eq(state.as_bytes()).into());
        if !state_ok {
            return Err(LoginError::BadState);
        }
        if let Some(e) = &q.error {
            return Err(LoginError::Denied(e.chars().take(100).collect()));
        }
        let code = q.code.as_deref().ok_or(LoginError::BadState)?;
        let token = self
            .exchange(code, verifier)
            .await
            .map_err(LoginError::Failed)?;
        let claims = decode_claims(&token).map_err(LoginError::Failed)?;
        self.check(&claims, nonce, now)
    }

    /// Trade the authorization code for an ID token.
    async fn exchange(&self, code: &str, verifier: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct TokenResponse {
            id_token: String,
        }
        let resp = self
            .http
            .post(&self.cfg.token_url)
            .form(&[
                ("code", code),
                ("client_id", &self.cfg.client_id),
                ("client_secret", &self.cfg.client_secret),
                ("redirect_uri", &self.redirect_uri),
                ("grant_type", "authorization_code"),
                ("code_verifier", verifier),
            ])
            .send()
            .await
            .context("calling Google's token endpoint")?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            bail!(
                "Google's token endpoint returned {status}: {}",
                body.chars().take(300).collect::<String>()
            );
        }
        Ok(resp
            .json::<TokenResponse>()
            .await
            .context("reading Google's token response")?
            .id_token)
    }

    fn check(&self, c: &Claims, nonce: &str, now: i64) -> Result<String, LoginError> {
        let fail = |msg: &str| Err(LoginError::Failed(anyhow!("ID token {msg}")));
        if !matches!(
            c.iss.as_str(),
            "https://accounts.google.com" | "accounts.google.com"
        ) {
            return fail("has an unexpected issuer");
        }
        if c.aud != self.cfg.client_id {
            return fail("is for a different client");
        }
        if c.exp <= now {
            return fail("has expired");
        }
        let nonce_ok: bool = c
            .nonce
            .as_deref()
            .is_some_and(|n| n.as_bytes().ct_eq(nonce.as_bytes()).into());
        if !nonce_ok {
            return Err(LoginError::BadState);
        }
        let Some(email) = c
            .email
            .as_deref()
            .filter(|_| c.email_verified)
            .map(str::to_ascii_lowercase)
        else {
            return Err(LoginError::NotAllowed(None));
        };
        // `hd` is the Workspace's primary domain, even when someone signs in
        // with an address at one of its alias domains, so check both: the
        // account is in an allowed Workspace, and its address is at an
        // allowed domain.
        let allowed_domain = |d: &str| self.cfg.domains.iter().any(|a| a == d);
        let email_domain = email.rsplit_once('@').map(|(_, d)| d).unwrap_or("");
        let allowed =
            c.hd.as_deref()
                .map(str::to_ascii_lowercase)
                .is_some_and(|hd| allowed_domain(&hd))
                && allowed_domain(email_domain);
        if allowed {
            Ok(email)
        } else {
            Err(LoginError::NotAllowed(Some(email)))
        }
    }

    /// The cookie for a signed-in `email`.
    pub fn session_cookie(&self, email: &str, now: i64) -> String {
        let secs = self.cfg.session_length.as_secs() as i64;
        let value = self.seal(SESSION_COOKIE, &format!("{}|{email}", now + secs));
        self.cookie(SESSION_COOKIE, &value, "/ui", secs)
    }

    pub fn clear_session_cookie(&self) -> String {
        self.cookie(SESSION_COOKIE, "", "/ui", 0)
    }

    pub fn clear_login_cookie(&self) -> String {
        self.cookie(LOGIN_COOKIE, "", "/ui/auth", 0)
    }

    /// The signed-in email address, if the request has a valid session for
    /// an allowed domain.
    pub fn user(&self, headers: &HeaderMap, now: i64) -> Option<String> {
        let email =
            self.open_unexpired(SESSION_COOKIE, read_cookie(headers, SESSION_COOKIE)?, now)?;
        let (_, domain) = email.rsplit_once('@')?;
        self.cfg
            .domains
            .iter()
            .any(|d| d == domain)
            .then_some(email)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn login() -> GoogleLogin {
        let cfg = Config::parse(&format!(
            "{}dashboard:\n  enabled: true\n  google: {{ client_id: cid, client_secret: s, domains: [Example.com] }}\n",
            crate::config::tests::SAMPLE
        ))
        .unwrap();
        GoogleLogin::new(&cfg).unwrap().unwrap()
    }

    fn with_cookie(c: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(COOKIE, HeaderValue::from_str(c).unwrap());
        h
    }

    fn claims(email: &str, hd: Option<&str>) -> Claims {
        Claims {
            iss: "https://accounts.google.com".into(),
            aud: "cid".into(),
            exp: 2000,
            nonce: Some("n".into()),
            email: Some(email.into()),
            email_verified: true,
            hd: hd.map(Into::into),
        }
    }

    #[test]
    fn sessions_are_signed_and_expire() {
        let g = login();
        let set = g.session_cookie("alice@example.com", 1000);
        assert!(set.contains("HttpOnly") && set.contains("SameSite=Lax"));
        // The sample's public_url is https://, so the cookie is Secure.
        assert!(set.contains("; Secure"));
        let value = set.split(';').next().unwrap();
        assert_eq!(
            g.user(&with_cookie(&format!("other=1; {value}")), 1001)
                .as_deref(),
            Some("alice@example.com")
        );
        // Expired after the session length (12h by default).
        assert!(g.user(&with_cookie(value), 1000 + 12 * 3600).is_none());
        // Tampered or signed with another key.
        let (data, sig) = value["cmm_session=".len()..].split_once('.').unwrap();
        let forged = B64.encode("9999999999|mallory@example.com");
        // A sign-in attempt cookie, which anyone can get, isn't a session.
        let (_, login_cookie) = g.start(1000).unwrap();
        let login_value = &login_cookie.split(';').next().unwrap()["cmm_login=".len()..];
        assert!(g
            .user(&with_cookie(&format!("cmm_session={login_value}")), 1001)
            .is_none());
        assert!(g
            .user(&with_cookie(&format!("cmm_session={forged}.{sig}")), 1001)
            .is_none());
        assert!(login().user(&with_cookie(value), 1001).is_none());
        assert!(g
            .user(&with_cookie(&format!("cmm_session={data}")), 1001)
            .is_none());
        // A session for a domain that isn't allowed.
        let other = g.session_cookie("bob@other.com", 1000);
        assert!(g
            .user(&with_cookie(other.split(';').next().unwrap()), 1001)
            .is_none());
    }

    #[test]
    fn values_are_signed_for_one_cookie() {
        let g = login();
        let value = g.seal(LOGIN_COOKIE, "9999999999|alice@example.com");
        assert!(g.open(LOGIN_COOKIE, &value).is_some());
        assert!(g.open(SESSION_COOKIE, &value).is_none());
    }

    #[test]
    fn allows_workspace_alias_domains() {
        let cfg = Config::parse(&format!(
            "{}dashboard:\n  enabled: true\n  google: {{ client_id: cid, client_secret: s, domains: [example.com, example.org] }}\n",
            crate::config::tests::SAMPLE
        ))
        .unwrap();
        let g = GoogleLogin::new(&cfg).unwrap().unwrap();
        // Google sends the primary domain in `hd` for an alias address.
        assert_eq!(
            g.check(&claims("bob@example.org", Some("example.com")), "n", 1000)
                .unwrap(),
            "bob@example.org"
        );
        // Another Workspace using an allowed domain's name in the address
        // can't: its `hd` isn't allowed.
        assert!(g
            .check(&claims("bob@example.com", Some("other.com")), "n", 1000)
            .is_err());
    }

    #[test]
    fn checks_id_token_claims() {
        let g = login();
        assert_eq!(
            g.check(&claims("Alice@Example.com", Some("example.com")), "n", 1000)
                .unwrap(),
            "alice@example.com"
        );
        for (c, nonce, why) in [
            (claims("bob@gmail.com", None), "n", "personal account"),
            (
                claims("bob@other.com", Some("other.com")),
                "n",
                "other domain",
            ),
            (
                claims("bob@other.com", Some("example.com")),
                "n",
                "email outside hd",
            ),
            (
                claims("a@example.com", Some("example.com")),
                "x",
                "wrong nonce",
            ),
            (
                Claims {
                    email_verified: false,
                    ..claims("a@example.com", Some("example.com"))
                },
                "n",
                "unverified",
            ),
            (
                Claims {
                    aud: "other".into(),
                    ..claims("a@example.com", Some("example.com"))
                },
                "n",
                "audience",
            ),
            (
                Claims {
                    iss: "https://evil".into(),
                    ..claims("a@example.com", Some("example.com"))
                },
                "n",
                "issuer",
            ),
            (
                Claims {
                    exp: 999,
                    ..claims("a@example.com", Some("example.com"))
                },
                "n",
                "expired",
            ),
        ] {
            assert!(g.check(&c, nonce, 1000).is_err(), "{why}");
        }
    }

    #[test]
    fn login_redirect_carries_pkce_and_domain_hint() {
        let g = login();
        let (url, cookie) = g.start(1000).unwrap();
        let (base, query) = url.split_once('?').unwrap();
        assert_eq!(base, "https://accounts.google.com/o/oauth2/v2/auth");
        let q: Vec<(String, String)> = serde_urlencoded::from_str(query).unwrap();
        let get = |k: &str| q.iter().find(|(f, _)| f == k).map(|(_, v)| v.clone());
        assert_eq!(get("hd").as_deref(), Some("example.com"));
        assert_eq!(get("code_challenge_method").as_deref(), Some("S256"));
        assert_eq!(
            get("redirect_uri").as_deref(),
            Some("https://pager.example.com/ui/auth/callback")
        );
        assert!(cookie.starts_with("cmm_login=") && cookie.contains("Path=/ui/auth"));
    }
}
