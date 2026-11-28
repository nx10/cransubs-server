//! A coarse, privacy-preserving classification of who sends a request, for the usage log.
//!
//! Only the fixed enum names below are ever logged: never IPs, raw `User-Agent` or `Origin`
//! values, or anything else from the request.

use axum::http::{HeaderMap, header};
use std::sync::atomic::{AtomicU64, Ordering};

const SITE_ORIGIN: &str = "https://nx10.github.io";

/// Where a request comes from, judged by its `Origin` and `Sec-Fetch-*` headers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Client {
    /// The cransubs site.
    Site,
    /// The site running on `http://localhost`.
    Dev,
    /// A browser, but not from a known origin (e.g. opening the URL directly).
    Browser,
    /// Some other website's origin.
    OtherOrigin,
    /// Neither `Origin` nor `Sec-Fetch-*` headers: a script, monitor or crawler.
    Script,
}

impl Client {
    const COUNT: usize = 5;

    pub fn of(headers: &HeaderMap) -> Self {
        if let Some(origin) = headers.get(header::ORIGIN) {
            return match origin.to_str() {
                Ok(SITE_ORIGIN) => Client::Site,
                Ok(origin) if is_localhost(origin) => Client::Dev,
                _ => Client::OtherOrigin,
            };
        }
        if headers.contains_key("sec-fetch-mode") || headers.contains_key("sec-fetch-site") {
            Client::Browser
        } else {
            Client::Script
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Client::Site => "site",
            Client::Dev => "dev",
            Client::Browser => "browser",
            Client::OtherOrigin => "other_origin",
            Client::Script => "script",
        }
    }
}

/// `http://localhost` with an optional numeric port.
fn is_localhost(origin: &str) -> bool {
    origin.strip_prefix("http://localhost").is_some_and(|rest| {
        rest.is_empty()
            || rest
                .strip_prefix(':')
                .is_some_and(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// A coarse bucket of the `User-Agent` header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Agent {
    Curl,
    R,
    Python,
    Node,
    Go,
    Monitor,
    Bot,
    Browser,
    None,
    Other,
}

impl Agent {
    pub fn of(headers: &HeaderMap) -> Self {
        let Some(agent) = headers.get(header::USER_AGENT) else {
            return Agent::None;
        };
        // Invalid UTF-8 cannot be matched; treat the bytes lossily.
        Self::classify(&String::from_utf8_lossy(agent.as_bytes()).to_ascii_lowercase())
    }

    /// Classifies a lowercased `User-Agent`; the first matching bucket wins.
    fn classify(ua: &str) -> Self {
        let any = |needles: &[&str]| needles.iter().any(|needle| ua.contains(needle));
        if ua.starts_with("curl/") {
            Agent::Curl
        } else if (ua.contains("libcurl") && ua.contains("r ("))
            || any(&["httr", "r-curl"])
            || ua.starts_with("r ")
        {
            Agent::R
        } else if any(&["python-requests", "python-urllib", "aiohttp", "httpx"]) {
            Agent::Python
        } else if any(&["node-fetch", "undici", "axios", "node"]) {
            Agent::Node
        } else if ua.contains("go-http-client") {
            Agent::Go
        } else if any(&[
            "uptimerobot",
            "betteruptime",
            "better stack",
            "pingdom",
            "statuscake",
            "uptime-kuma",
            "healthchecks",
            "freshping",
            "site24x7",
        ]) {
            Agent::Monitor
        // Match crawler tokens like "Googlebot/2.1" or "bot.html", not "bot" anywhere:
        // device models such as "CUBOT_X30" appear in ordinary browser UAs.
        } else if any(&["bot/", "bot;", "bot.htm", "crawler", "spider"]) {
            Agent::Bot
        } else if ua.contains("mozilla/") {
            Agent::Browser
        } else {
            Agent::Other
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Agent::Curl => "curl",
            Agent::R => "r",
            Agent::Python => "python",
            Agent::Node => "node",
            Agent::Go => "go",
            Agent::Monitor => "monitor",
            Agent::Bot => "bot",
            Agent::Browser => "browser",
            Agent::None => "none",
            Agent::Other => "other",
        }
    }
}

/// Requests per `Client` class since start.
#[derive(Default)]
pub struct ClientCounters([AtomicU64; Client::COUNT]);

impl ClientCounters {
    pub fn record(&self, client: Client) {
        self.0[client as usize].fetch_add(1, Ordering::Relaxed);
    }

    pub fn get(&self, client: Client) -> u64 {
        self.0[client as usize].load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for &(name, value) in pairs {
            headers.insert(name, HeaderValue::from_static(value));
        }
        headers
    }

    #[test]
    fn classifies_clients_by_origin_and_fetch_metadata() {
        let cases = [
            (vec![("origin", "https://nx10.github.io")], Client::Site),
            (
                vec![
                    ("origin", "https://nx10.github.io"),
                    ("sec-fetch-mode", "cors"),
                ],
                Client::Site,
            ),
            (vec![("origin", "http://localhost:5173")], Client::Dev),
            (vec![("origin", "http://localhost")], Client::Dev),
            (
                vec![("origin", "http://localhost:5173.evil.com")],
                Client::OtherOrigin,
            ),
            (
                vec![("origin", "http://localhost.evil.com")],
                Client::OtherOrigin,
            ),
            (
                vec![("origin", "https://nx10.github.io.evil.com")],
                Client::OtherOrigin,
            ),
            (vec![("origin", "https://example.org")], Client::OtherOrigin),
            (vec![("origin", "null")], Client::OtherOrigin),
            (vec![("sec-fetch-mode", "navigate")], Client::Browser),
            (vec![("sec-fetch-site", "none")], Client::Browser),
            (vec![("user-agent", "curl/8.4.0")], Client::Script),
            (vec![], Client::Script),
        ];
        for (pairs, expected) in cases {
            assert_eq!(Client::of(&headers(&pairs)), expected, "{pairs:?}");
        }
    }

    #[test]
    fn classifies_user_agents() {
        use Agent::*;
        let cases = [
            ("curl/8.4.0", Curl),
            ("curl/7.81.0", Curl),
            (
                "R (4.4.1 x86_64-pc-linux-gnu x86_64 linux-gnu) libcurl/8.5.0",
                R,
            ),
            ("libcurl/8.4.0 r-curl/5.1.0 httr/1.4.7", R),
            ("httr2/1.0.1 r-curl/5.2.1 libcurl/8.6.0", R),
            ("R (4.3.2 aarch64-apple-darwin20 arm64 darwin20)", R),
            ("python-requests/2.31.0", Python),
            ("Python-urllib/3.12", Python),
            ("Python/3.11 aiohttp/3.9.1", Python),
            ("python-httpx/0.27.0", Python),
            (
                "node-fetch/1.0 (+https://github.com/bitinn/node-fetch)",
                Node,
            ),
            ("undici", Node),
            ("axios/1.6.7", Node),
            ("node", Node),
            ("Go-http-client/1.1", Go),
            ("Go-http-client/2.0", Go),
            (
                "Mozilla/5.0+(compatible; UptimeRobot/2.0; http://www.uptimerobot.com/)",
                Monitor,
            ),
            (
                "Better Stack Better Uptime Bot Mozilla/5.0 (X11; Linux x86_64)",
                Monitor,
            ),
            (
                "Pingdom.com_bot_version_1.4_(http://www.pingdom.com/)",
                Monitor,
            ),
            ("Uptime-Kuma/1.23.11", Monitor),
            ("Site24x7", Monitor),
            (
                "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)",
                Bot,
            ),
            (
                "Mozilla/5.0 (compatible; bingbot/2.0; +http://www.bing.com/bingbot.htm)",
                Bot,
            ),
            (
                "Sogou web spider/4.0(+http://www.sogou.com/docs/help/webmasters.htm#07)",
                Bot,
            ),
            ("SomeCrawler/1.0", Bot),
            (
                "Mozilla/5.0 (Linux; Android 12; CUBOT_X30) AppleWebKit/537.36 (KHTML, like Gecko) \
                 Chrome/131.0.0.0 Mobile Safari/537.36",
                Browser,
            ),
            (
                "Mozilla/5.0 (Linux; Android 13; CUBOT KINGKONG 9) AppleWebKit/537.36 \
                 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36",
                Browser,
            ),
            (
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) \
                 Chrome/131.0.0.0 Safari/537.36",
                Browser,
            ),
            (
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 14.7; rv:133.0) Gecko/20100101 \
                 Firefox/133.0",
                Browser,
            ),
            (
                "Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) AppleWebKit/605.1.15 \
                 (KHTML, like Gecko) Version/18.1 Mobile/15E148 Safari/604.1",
                Browser,
            ),
            ("Wget/1.21.4", Other),
            ("PostmanRuntime/7.39.0", Other),
            ("", Other),
        ];
        for (ua, expected) in cases {
            let mut headers = HeaderMap::new();
            headers.insert(header::USER_AGENT, HeaderValue::from_str(ua).unwrap());
            assert_eq!(Agent::of(&headers), expected, "{ua}");
        }
        assert_eq!(Agent::of(&HeaderMap::new()), None);
    }

    #[test]
    fn counters_summarize_per_class() {
        let counters = ClientCounters::default();
        counters.record(Client::Site);
        counters.record(Client::Site);
        counters.record(Client::Script);
        assert_eq!(counters.get(Client::Site), 2);
        assert_eq!(counters.get(Client::Script), 1);
        assert_eq!(counters.get(Client::Dev), 0);
        // Every variant has its own counter.
        assert_eq!(Client::Script as usize, Client::COUNT - 1);
    }
}
