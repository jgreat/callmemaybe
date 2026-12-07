//! Configuration file loading and validation.
//!
//! The config is YAML. Any `${VAR}` reference is replaced with the value of
//! that environment variable before parsing, which is how secrets (Twilio auth
//! token, webhook token) get in without being written into the file.

use std::{collections::HashSet, time::Duration};

use anyhow::{bail, Context, Result};
use jiff::Timestamp;
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub server: ServerConfig,
    #[serde(default)]
    pub database: DatabaseConfig,
    pub provider: ProviderConfig,
    pub people: Vec<Person>,
    pub rotation: RotationConfig,
    #[serde(default)]
    pub overrides: Vec<Override>,
    pub escalation: EscalationConfig,
    /// Public SMS terms, privacy policy and consent form. Not served if unset.
    #[serde(default)]
    pub legal: Option<LegalConfig>,
}

/// Values filled into the pages served at `/legal/...`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegalConfig {
    /// Who sends the texts, e.g. `Example Corp`.
    pub organization: String,
    /// Where people can get help or ask about their data.
    pub support_email: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    #[serde(default = "default_listen")]
    pub listen: String,
    /// Externally reachable base URL (e.g. `https://callmemaybe.example.com`).
    /// The voice provider calls back to this, so it must be public.
    pub public_url: String,
    /// Bearer token Grafana must send on the webhook.
    pub webhook_token: String,
    /// Bearer token for the `/api` endpoints. If unset, the API is disabled.
    #[serde(default)]
    pub api_token: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatabaseConfig {
    /// Path to the SQLite file, or `:memory:`.
    #[serde(default = "default_db_path")]
    pub path: String,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            path: default_db_path(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum ProviderConfig {
    /// Place real calls through Twilio Programmable Voice.
    Twilio {
        account_sid: String,
        auth_token: String,
        /// Twilio number to call from, E.164.
        from_number: String,
        /// Optional TwiML `<Say voice=...>`, e.g. `Polly.Joanna`.
        #[serde(default)]
        voice: Option<String>,
        /// Override the API base URL (for tests). Defaults to Twilio's.
        #[serde(default)]
        api_base: Option<String>,
        /// Send texts for `via: sms` steps. Off by default: US texting needs
        /// A2P 10DLC or toll-free registration. While off, those steps call.
        #[serde(default)]
        sms: bool,
    },
    /// Do not call anyone; just log what would have been called. For dev/testing.
    Log {
        /// Log texts for `via: sms` steps instead of calls. Off by default.
        #[serde(default)]
        sms: bool,
    },
}

impl ProviderConfig {
    /// Whether `via: sms` steps text. If not, they call instead.
    pub fn sms_enabled(&self) -> bool {
        match self {
            ProviderConfig::Twilio { sms, .. } | ProviderConfig::Log { sms } => *sms,
        }
    }
}

#[derive(Debug, Clone, Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Person {
    pub name: String,
    /// E.164 phone number, e.g. `+15551234567`.
    pub phone: String,
    /// Whether this person may be texted. If `false` (they didn't agree to
    /// texts, or opted out), `via: sms` steps call them instead, with the
    /// step's own `ack_timeout`.
    #[serde(default = "yes")]
    pub sms: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RotationConfig {
    /// When the first shift (members[0]) starts. Include an offset.
    pub start: Timestamp,
    /// Shift length, e.g. `7d`, `12h`.
    #[serde(deserialize_with = "duration::deserialize")]
    pub shift_length: Duration,
    /// People (by name) in rotation order.
    pub members: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Override {
    pub person: String,
    pub start: Timestamp,
    pub end: Timestamp,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EscalationConfig {
    /// How long to wait for an acknowledgement after each page, unless the
    /// step sets its own.
    #[serde(deserialize_with = "duration::deserialize")]
    pub ack_timeout: Duration,
    pub steps: Vec<EscalationStep>,
    /// How many extra times to run the whole chain after the last step.
    #[serde(default)]
    pub repeat: u32,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EscalationStep {
    /// `oncall`, `next` (next person in the rotation), or a person's name.
    pub target: Target,
    /// How to reach the target: `call` (default) or `sms`.
    #[serde(default)]
    pub via: Channel,
    /// How many times to page this target before moving to the next step.
    #[serde(default = "one")]
    pub attempts: u32,
    /// How long to wait for an acknowledgement after each page in this step.
    /// Defaults to `escalation.ack_timeout`.
    #[serde(default, deserialize_with = "duration::deserialize_opt")]
    pub ack_timeout: Option<Duration>,
}

impl EscalationStep {
    pub fn ack_timeout(&self, esc: &EscalationConfig) -> Duration {
        self.ack_timeout.unwrap_or(esc.ack_timeout)
    }
}

/// How a person is paged.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    #[default]
    Call,
    Sms,
}

impl Channel {
    pub fn as_str(self) -> &'static str {
        match self {
            Channel::Call => "call",
            Channel::Sms => "sms",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(from = "String")]
pub enum Target {
    OnCall,
    Next,
    Person(String),
}

impl From<String> for Target {
    fn from(s: String) -> Self {
        match s.as_str() {
            "oncall" => Target::OnCall,
            "next" => Target::Next,
            _ => Target::Person(s),
        }
    }
}

fn default_listen() -> String {
    "0.0.0.0:8080".into()
}

fn default_db_path() -> String {
    "callmemaybe.db".into()
}

fn one() -> u32 {
    1
}

fn yes() -> bool {
    true
}

impl Config {
    pub fn load(path: &str) -> Result<Self> {
        let raw =
            std::fs::read_to_string(path).with_context(|| format!("reading config file {path}"))?;
        Self::parse(&raw).with_context(|| format!("loading config file {path}"))
    }

    pub fn parse(raw: &str) -> Result<Self> {
        // Parse first, then substitute inside string values, so env values
        // containing quotes, backslashes, `#`, etc. are taken literally.
        let mut doc: yaml_serde::Value = yaml_serde::from_str(raw).context("parsing YAML")?;
        expand_env_in(&mut doc)?;
        let mut cfg: Config = yaml_serde::from_value(doc).context("reading config")?;
        cfg.server.public_url = cfg.server.public_url.trim_end_matches('/').to_string();
        // An empty API token (e.g. unset secret) means "API disabled".
        cfg.server.api_token = cfg.server.api_token.take().filter(|t| !t.trim().is_empty());
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<()> {
        let url = &self.server.public_url;
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            bail!("server.public_url must start with http:// or https://");
        }
        if self.server.webhook_token.trim().is_empty() {
            bail!("server.webhook_token must not be empty");
        }

        let mut names = HashSet::new();
        for p in &self.people {
            if !names.insert(p.name.as_str()) {
                bail!("duplicate person name {:?}", p.name);
            }
            if p.name == "oncall" || p.name == "next" {
                bail!("person name {:?} is reserved", p.name);
            }
            if !is_e164(&p.phone) {
                bail!(
                    "person {:?} phone {:?} must be E.164 (e.g. +15551234567)",
                    p.name,
                    p.phone
                );
            }
        }
        let known = |name: &str, ctx: &str| -> Result<()> {
            if names.contains(name) {
                Ok(())
            } else {
                bail!("{ctx} references unknown person {name:?}")
            }
        };

        if self.rotation.members.is_empty() {
            bail!("rotation.members must not be empty");
        }
        for m in &self.rotation.members {
            known(m, "rotation.members")?;
        }
        if self.rotation.shift_length < Duration::from_secs(60) {
            bail!("rotation.shift_length must be at least 1m");
        }
        if self.rotation.shift_length > MAX_DURATION {
            bail!("rotation.shift_length must be at most 365d");
        }
        // Scheduling math is in whole seconds; reject anything it would truncate.
        if self.rotation.start.subsec_nanosecond() != 0 {
            bail!("rotation.start must not have fractional seconds");
        }

        for (i, o) in self.overrides.iter().enumerate() {
            known(&o.person, &format!("overrides[{i}]"))?;
            if o.end <= o.start {
                bail!("overrides[{i}] end must be after start");
            }
        }

        if let ProviderConfig::Twilio {
            account_sid,
            auth_token,
            from_number,
            ..
        } = &self.provider
        {
            if account_sid.trim().is_empty() {
                bail!("provider.account_sid must not be empty");
            }
            // An empty token would make callback signatures forgeable
            // (HMAC with a publicly known empty key).
            if auth_token.trim().is_empty() {
                bail!("provider.auth_token must not be empty");
            }
            if !is_e164(from_number) {
                bail!("provider.from_number {from_number:?} must be E.164 (e.g. +15551234567)");
            }
        }

        if let Some(legal) = &self.legal {
            if legal.organization.trim().is_empty() {
                bail!("legal.organization must not be empty");
            }
            if !is_plain_email(&legal.support_email) {
                bail!(
                    "legal.support_email {:?} must be a plain email address (name@domain)",
                    legal.support_email
                );
            }
        }

        if self.escalation.steps.is_empty() {
            bail!("escalation.steps must not be empty");
        }
        if self.escalation.ack_timeout.is_zero() {
            bail!("escalation.ack_timeout must be greater than zero");
        }
        if self.escalation.ack_timeout > MAX_DURATION {
            bail!("escalation.ack_timeout must be at most 365d");
        }
        for (i, s) in self.escalation.steps.iter().enumerate() {
            if s.attempts == 0 {
                bail!("escalation.steps[{i}].attempts must be at least 1");
            }
            if let Some(t) = s.ack_timeout {
                if t.is_zero() {
                    bail!("escalation.steps[{i}].ack_timeout must be greater than zero");
                }
                if t > MAX_DURATION {
                    bail!("escalation.steps[{i}].ack_timeout must be at most 365d");
                }
            }
            if let Target::Person(name) = &s.target {
                known(name, &format!("escalation.steps[{i}]"))?;
            }
        }
        Ok(())
    }
}

/// E.164: `+`, a non-zero country-code digit, at most 15 digits total.
/// (The 7-digit minimum is a sanity floor; the shortest real numbers are ~7.)
fn is_e164(phone: &str) -> bool {
    let Some(digits) = phone.strip_prefix('+') else {
        return false;
    };
    (7..=15).contains(&digits.len())
        && digits.chars().all(|c| c.is_ascii_digit())
        && !digits.starts_with('0')
}

/// `name@domain.tld` with no characters that would change a `mailto:` link
/// (`?`, `&`, `,`, `%` escapes, whitespace, ...). Not a full RFC 5322 check.
fn is_plain_email(s: &str) -> bool {
    let Some((local, domain)) = s.split_once('@') else {
        return false;
    };
    let local_ok = !local.is_empty()
        && local
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c));
    // At least two labels, each non-empty, alphanumeric or `-`, and not
    // starting or ending with `-`.
    let label_ok = |l: &str| {
        !l.is_empty()
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    };
    local_ok && domain.contains('.') && domain.split('.').all(label_ok)
}

/// Replace `${VAR}` in every string value (not keys) of a parsed YAML document.
fn expand_env_in(v: &mut yaml_serde::Value) -> Result<()> {
    use yaml_serde::Value;
    match v {
        Value::String(s) if s.contains("${") => *s = expand_env(s)?,
        Value::Sequence(items) => items.iter_mut().try_for_each(expand_env_in)?,
        Value::Mapping(map) => map.values_mut().try_for_each(expand_env_in)?,
        Value::Tagged(t) => expand_env_in(&mut t.value)?,
        _ => {}
    }
    Ok(())
}

/// Replace `${VAR}` with the value of environment variable `VAR`.
fn expand_env(input: &str) -> Result<String> {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let end = after.find('}').context("unterminated ${ in config")?;
        let name = &after[..end];
        let value = std::env::var(name)
            .with_context(|| format!("config references ${{{name}}} but it is not set"))?;
        out.push_str(&value);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Upper bound for configured durations, so the scheduling math (seconds
/// added to timestamps) can't overflow.
const MAX_DURATION: Duration = Duration::from_secs(365 * 86400);

/// Deserializes a duration written as a whole number followed by one unit:
/// `s` (seconds), `m` (minutes), `h` (hours) or `d` (days, 24 hours), e.g.
/// `90s`, `5m`, `12h`, `7d`.
pub(crate) mod duration {
    use std::time::Duration;

    use serde::{de::Error, Deserialize, Deserializer};

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
        let s = String::deserialize(d)?;
        parse(&s).ok_or_else(|| {
            D::Error::custom(format!(
                "invalid duration {s:?}: expected a whole number followed by s, m, h or d (e.g. 5m, 7d)"
            ))
        })
    }

    pub fn deserialize_opt<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Duration>, D::Error> {
        deserialize(d).map(Some)
    }

    /// Parse a duration such as `5m` or `7d`; `None` if it isn't one.
    pub(crate) fn parse(s: &str) -> Option<Duration> {
        let unit = match s.chars().last()? {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86400,
            _ => return None,
        };
        let digits = &s[..s.len() - 1];
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let n: u64 = digits.parse().ok()?;
        Some(Duration::from_secs(n.checked_mul(unit)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub const SAMPLE: &str = r#"
server:
  public_url: https://pager.example.com/
  webhook_token: secret
provider:
  type: log
people:
  - { name: alice, phone: "+15550000001" }
  - { name: bob, phone: "+15550000002" }
rotation:
  start: 2026-01-05T09:00:00-06:00
  shift_length: 7d
  members: [alice, bob]
escalation:
  ack_timeout: 5m
  steps:
    - { target: oncall, attempts: 2 }
    - { target: next }
    - { target: alice }
"#;

    #[test]
    fn parses_sample() {
        let cfg = Config::parse(SAMPLE).unwrap();
        assert_eq!(cfg.server.public_url, "https://pager.example.com");
        assert_eq!(cfg.escalation.steps[0].target, Target::OnCall);
        assert_eq!(cfg.escalation.steps[0].attempts, 2);
        assert_eq!(cfg.escalation.steps[1].target, Target::Next);
        assert_eq!(
            cfg.escalation.steps[2].target,
            Target::Person("alice".into())
        );
        assert_eq!(cfg.rotation.shift_length, Duration::from_secs(7 * 86400));
    }

    #[test]
    fn example_config_is_valid() {
        for v in [
            "WEBHOOK_TOKEN",
            "API_TOKEN",
            "TWILIO_ACCOUNT_SID",
            "TWILIO_AUTH_TOKEN",
        ] {
            std::env::set_var(v, "x");
        }
        Config::parse(include_str!("../config.example.yaml")).unwrap();
        Config::parse(include_str!("../.devcontainer/config.dev.yaml")).unwrap();
    }

    #[test]
    fn validates_e164() {
        for ok in [
            "+15551234567",
            "+442071234567",
            "+6831234",
            "+123456789012345",
        ] {
            assert!(is_e164(ok), "{ok} should be valid");
        }
        for bad in [
            "15551234567",       // no +
            "+05551234567",      // leading zero
            "+1234567890123456", // 16 digits
            "+123456",           // too short
            "+1 555 123 4567",   // spaces
            "+1555123456a",
        ] {
            assert!(!is_e164(bad), "{bad} should be invalid");
        }
    }

    #[test]
    fn rejects_blank_twilio_credentials() {
        let twilio = |sid: &str, token: &str, from: &str| {
            SAMPLE.replace(
                "provider:\n  type: log",
                &format!(
                    "provider:\n  type: twilio\n  account_sid: \"{sid}\"\n  auth_token: \"{token}\"\n  from_number: \"{from}\""
                ),
            )
        };
        Config::parse(&twilio("AC1", "tok", "+15550000000")).unwrap();
        for (bad, what) in [
            (twilio("AC1", "", "+15550000000"), "auth_token"),
            (twilio("AC1", "  ", "+15550000000"), "auth_token"),
            (twilio("", "tok", "+15550000000"), "account_sid"),
            (twilio("AC1", "tok", "5550000000"), "from_number"),
        ] {
            let err = format!("{:#}", Config::parse(&bad).unwrap_err());
            assert!(err.contains(what), "{what}: {err}");
        }
    }

    #[test]
    fn parses_duration_formats() {
        for (input, secs) in [
            ("7d", 7 * 86400),
            ("12h", 12 * 3600),
            ("90m", 5400),
            ("90s", 90),
        ] {
            let cfg = Config::parse(
                &SAMPLE.replace("shift_length: 7d", &format!("shift_length: {input}")),
            )
            .unwrap_or_else(|e| panic!("{input}: {e:#}"));
            assert_eq!(
                cfg.rotation.shift_length,
                Duration::from_secs(secs),
                "{input}"
            );
        }
        for input in [
            "1week", "2w", "1mo", "5min", "1h 30m", "1h30m", "60.5s", "1.5h", "-5m", "+5m", "5",
            "m", "", "5 m", "5M",
        ] {
            let err = Config::parse(
                &SAMPLE.replace("shift_length: 7d", &format!("shift_length: \"{input}\"")),
            )
            .unwrap_err();
            assert!(
                format!("{err:#}").contains("invalid duration"),
                "{input}: {err:#}"
            );
        }
        // ack_timeout uses the same parser.
        let err =
            Config::parse(&SAMPLE.replace("ack_timeout: 5m", "ack_timeout: 5min")).unwrap_err();
        assert!(format!("{err:#}").contains("invalid duration"), "{err:#}");
    }

    #[test]
    fn rejects_durations_over_a_year() {
        for (field, value) in [("shift_length", "366d"), ("ack_timeout", "99999999999d")] {
            let from = if field == "shift_length" {
                "shift_length: 7d"
            } else {
                "ack_timeout: 5m"
            };
            let err =
                Config::parse(&SAMPLE.replace(from, &format!("{field}: {value}"))).unwrap_err();
            assert!(
                format!("{err:#}").contains("at most 365d"),
                "{field}: {err:#}"
            );
        }
        let cfg = Config::parse(&SAMPLE.replace("shift_length: 7d", "shift_length: 365d")).unwrap();
        assert_eq!(cfg.rotation.shift_length, MAX_DURATION);
    }

    #[test]
    fn rejects_fractional_seconds_in_rotation_start() {
        let err = Config::parse(&SAMPLE.replace(
            "start: 2026-01-05T09:00:00-06:00",
            "start: 2026-01-05T09:00:00.5-06:00",
        ))
        .unwrap_err();
        assert!(format!("{err:#}").contains("fractional seconds"));
    }

    #[test]
    fn validates_legal() {
        let with = |org: &str, email: &str| {
            format!("{SAMPLE}legal: {{ organization: \"{org}\", support_email: \"{email}\" }}\n")
        };
        for ok in [
            "oncall@example.com",
            "on-call+pager@mail.example-corp.co.uk",
        ] {
            Config::parse(&with("Example Corp", ok)).unwrap_or_else(|e| panic!("{ok}: {e:#}"));
        }
        let cfg = Config::parse(&with("Example Corp", "oncall@example.com")).unwrap();
        assert_eq!(cfg.legal.unwrap().organization, "Example Corp");
        assert!(Config::parse(SAMPLE).unwrap().legal.is_none());
        for (org, email, err) in [
            ("", "oncall@example.com", "legal.organization"),
            ("Example Corp", "oncall", "legal.support_email"),
            ("Example Corp", "on call@example.com", "legal.support_email"),
            ("Example Corp", "a@", "legal.support_email"),
            ("Example Corp", "@example.com", "legal.support_email"),
            ("Example Corp", "a@localhost", "legal.support_email"),
            (
                "Example Corp",
                "a@example.com?cc=b@example.com",
                "legal.support_email",
            ),
            ("Example Corp", "a@b@example.com", "legal.support_email"),
            ("Example Corp", "a%2Bb@example.com", "legal.support_email"),
            ("Example Corp", "a@example..com", "legal.support_email"),
            ("Example Corp", "a@-.com", "legal.support_email"),
            ("Example Corp", "a@example-.com", "legal.support_email"),
            ("Example Corp", "a@.example.com", "legal.support_email"),
        ] {
            let e = Config::parse(&with(org, email)).unwrap_err();
            assert!(format!("{e:#}").contains(err), "{org:?} {email:?}: {e:#}");
        }
    }

    #[test]
    fn rejects_unknown_provider_fields() {
        for typo in ["smss: true", "voise: Polly.Joanna"] {
            let bad = SAMPLE.replace(
                "provider:\n  type: log",
                &format!("provider:\n  type: log\n  {typo}"),
            );
            let err = format!("{:#}", Config::parse(&bad).unwrap_err());
            assert!(err.contains("unknown field"), "{typo}: {err}");
        }
    }

    #[test]
    fn texting_is_off_unless_provider_sms_is_set() {
        assert!(!Config::parse(SAMPLE).unwrap().provider.sms_enabled());
        let on = SAMPLE.replace(
            "provider:\n  type: log",
            "provider:\n  type: log\n  sms: true",
        );
        assert!(Config::parse(&on).unwrap().provider.sms_enabled());
        let twilio = SAMPLE.replace(
            "provider:\n  type: log",
            "provider:\n  type: twilio\n  account_sid: AC1\n  auth_token: tok\n  from_number: \"+15550000000\"",
        );
        assert!(!Config::parse(&twilio).unwrap().provider.sms_enabled());
        let twilio_on = twilio.replace(
            "from_number: \"+15550000000\"",
            "from_number: \"+15550000000\"\n  sms: true",
        );
        assert!(Config::parse(&twilio_on).unwrap().provider.sms_enabled());
    }

    #[test]
    fn people_take_texts_unless_sms_false() {
        let cfg = Config::parse(&SAMPLE.replace(
            r#"{ name: bob, phone: "+15550000002" }"#,
            r#"{ name: bob, phone: "+15550000002", sms: false }"#,
        ))
        .unwrap();
        assert!(cfg.people[0].sms);
        assert!(!cfg.people[1].sms);
    }

    #[test]
    fn parses_step_channel_and_timeout() {
        let cfg = Config::parse(&SAMPLE.replace(
            "- { target: next }",
            "- { target: next, via: sms, ack_timeout: 2m }",
        ))
        .unwrap();
        let esc = &cfg.escalation;
        assert_eq!(esc.steps[0].via, Channel::Call);
        assert_eq!(esc.steps[0].ack_timeout(esc), Duration::from_secs(300));
        assert_eq!(esc.steps[1].via, Channel::Sms);
        assert_eq!(esc.steps[1].ack_timeout(esc), Duration::from_secs(120));

        for (step, err) in [
            ("{ target: next, via: email }", "unknown variant"),
            ("{ target: next, ack_timeout: 0s }", "greater than zero"),
            ("{ target: next, ack_timeout: 366d }", "at most 365d"),
            ("{ target: next, ack_timeout: 2min }", "invalid duration"),
        ] {
            let e = Config::parse(&SAMPLE.replace("{ target: next }", step)).unwrap_err();
            assert!(format!("{e:#}").contains(err), "{step}: {e:#}");
        }
    }

    #[test]
    fn rejects_unknown_person() {
        let bad = SAMPLE.replace("members: [alice, bob]", "members: [alice, carol]");
        let err = Config::parse(&bad).unwrap_err();
        assert!(format!("{err:#}").contains("carol"));
    }

    #[test]
    fn expands_env() {
        std::env::set_var("CMM_TEST_TOKEN", "from-env");
        let cfg = Config::parse(
            &SAMPLE.replace("webhook_token: secret", "webhook_token: ${CMM_TEST_TOKEN}"),
        )
        .unwrap();
        assert_eq!(cfg.server.webhook_token, "from-env");
        assert!(expand_env("${CMM_DEFINITELY_UNSET_VAR}").is_err());
    }

    #[test]
    fn env_values_are_taken_literally() {
        let nasty = r#"a"b\nc'd # e: f"#;
        std::env::set_var("CMM_TEST_NASTY", nasty);
        let cfg = Config::parse(&SAMPLE.replace(
            "webhook_token: secret",
            "webhook_token: \"${CMM_TEST_NASTY}\" # ${CMM_UNSET_IN_COMMENT}",
        ))
        .unwrap();
        assert_eq!(cfg.server.webhook_token, nasty);
    }
}
