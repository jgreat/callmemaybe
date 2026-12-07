//! Public SMS terms, privacy policy and consent form.
//!
//! Twilio's A2P 10DLC and toll-free verification ask for links to these. The
//! text lives in `templates/legal/` and is compiled in; the organization name,
//! support email and public URL come from the `legal` config section. Pages
//! are rendered once at startup and served at `/legal/...`.

use crate::config::{Config, LegalConfig};

/// Path under `/legal`, page title, template.
const PAGES: &[(&str, &str, &str)] = &[
    (
        "sms-terms",
        "SMS Terms and Conditions",
        include_str!("../templates/legal/sms-terms.html"),
    ),
    (
        "sms-privacy",
        "SMS Privacy Policy",
        include_str!("../templates/legal/sms-privacy.html"),
    ),
    (
        "sms-consent",
        "Text Message Consent Form",
        include_str!("../templates/legal/sms-consent.html"),
    ),
];

const STYLE: &str = "\
body{font-family:system-ui,sans-serif;line-height:1.5;color:#222;margin:0}\
main{max-width:42rem;margin:0 auto;padding:2rem 1rem}\
h1{font-size:1.6rem;line-height:1.25}h2{font-size:1.2rem;margin-top:2rem}\
.updated{color:#666}\
blockquote{margin:1rem 0;padding:.5rem 1rem;border-left:4px solid #ccc;background:#f6f6f6;font-family:ui-monospace,monospace}\
.form,.admin{margin-top:2rem;border-top:1px solid #999;padding-top:1rem}\
.admin{font-size:.9rem;color:#444}\
.field{border-bottom:1px solid #000;padding-top:1.5rem}\
.field.short{width:50%}\
.box{display:inline-block;width:1em;height:1em;border:1px solid #000;vertical-align:-.15em;margin-right:.4em}\
@media print{main{padding:0}a{color:inherit;text-decoration:none}}";

/// The rendered pages as `(path, html)`, with `path` like `/legal/sms-terms`.
pub fn render(cfg: &Config, legal: &LegalConfig) -> Vec<(String, String)> {
    PAGES
        .iter()
        .map(|(path, title, template)| {
            let body = template
                .replace("{{organization}}", &escape(&legal.organization))
                .replace("{{support_email}}", &escape(&legal.support_email))
                .replace("{{public_url}}", &escape(&cfg.server.public_url));
            let html = format!(
                "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
                 <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
                 <title>{} - {}</title>\n<style>{STYLE}</style>\n</head>\n\
                 <body>\n<main>\n{body}</main>\n</body>\n</html>\n",
                escape(title),
                escape(&legal.organization),
            );
            (format!("/legal/{path}"), html)
        })
        .collect()
}

pub(crate) fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        Config::parse(
            r#"
server: { public_url: "https://pager.example.com", webhook_token: t }
provider: { type: log }
people: [{ name: alice, phone: "+15550000001" }]
rotation: { start: 2026-01-05T09:00:00Z, shift_length: 7d, members: [alice] }
escalation: { ack_timeout: 5m, steps: [{ target: oncall }] }
legal: { organization: "Smith & <Sons>", support_email: oncall@example.com }
"#,
        )
        .unwrap()
    }

    #[test]
    fn renders_every_page_with_values_filled_in_and_escaped() {
        let cfg = cfg();
        let pages = render(&cfg, cfg.legal.as_ref().unwrap());
        let paths: Vec<&str> = pages.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            paths,
            [
                "/legal/sms-terms",
                "/legal/sms-privacy",
                "/legal/sms-consent"
            ]
        );
        for (path, html) in &pages {
            assert!(!html.contains("{{"), "{path} has an unfilled placeholder");
            assert!(html.contains("Smith &amp; &lt;Sons&gt;"), "{path}");
            assert!(!html.contains("<Sons>"), "{path}");
            assert!(html.contains("oncall@example.com"), "{path}");
        }
        let terms = &pages[0].1;
        let privacy = &pages[1].1;
        let consent = &pages[2].1;
        // What US carriers and Twilio reviewers check for.
        for (page, html) in [("terms", terms), ("consent", consent)] {
            for phrase in [
                "<strong>STOP</strong>",
                "<strong>HELP</strong>",
                "Message and data rates may apply",
                "carriers are not liable for delayed or undelivered messages",
                "/legal/sms-privacy",
            ] {
                assert!(html.contains(phrase), "{page} is missing {phrase:?}");
            }
        }
        assert!(terms.contains("Message frequency varies"));
        assert!(consent.contains("Message frequency varies"));
        assert!(privacy.contains(
            "We do not sell, rent, or share your mobile phone number or SMS\nopt-in consent with third parties or affiliates for marketing or promotional\npurposes."
        ));
        assert!(terms.contains(r#"href="https://pager.example.com/legal/sms-privacy""#));
    }
}
