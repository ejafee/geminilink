use std::collections::VecDeque;

#[cfg(windows)]
mod native;
#[cfg(windows)]
pub use native::run;

#[derive(Default)]
struct Model {
    tab: usize,
    active: bool,
    status: String,
    url: String,
    pair: String,
    recent: VecDeque<String>,
    notice: String,
}

impl Model {
    fn receive(&mut self, message: &str) {
        let Some((key, value)) = message.split_once(':') else {
            return;
        };
        match key {
            "status" => {
                self.status = value.to_owned();
                if ["stopped", "error", "failed", "offline"]
                    .iter()
                    .any(|s| value.to_ascii_lowercase().starts_with(s))
                {
                    self.active = false;
                    self.pair.clear();
                    self.url.clear();
                    self.notice.clear();
                }
            }
            "url" => {
                self.notice.clear();
                self.url = if value.starts_with("https://")
                    && !value.chars().any(char::is_whitespace)
                    && !value.contains('\0')
                {
                    self.active = true;
                    value.to_owned()
                } else {
                    String::new()
                };
            }
            "pair" => {
                self.pair = value.to_owned();
                if !value.is_empty() {
                    self.tab = 0;
                    self.notice.clear();
                }
            }
            "log" => {
                self.recent.push_front(value.replace(['\r', '\n'], " "));
                self.recent.truncate(7);
            }
            _ => {}
        }
    }

    fn action(&mut self, id: usize) -> Option<&'static str> {
        match id {
            1..=4 if self.pair.is_empty() => self.tab = id - 1,
            5 if !self.active && self.pair.is_empty() => {
                self.active = true;
                self.status = "Starting…".into();
                self.notice.clear();
                return Some("start");
            }
            6 if self.active => {
                self.status = "Stopping…".into();
                self.pair.clear();
                self.url.clear();
                self.notice.clear();
                return Some("stop");
            }
            8 | 9 if !self.pair.is_empty() => {
                self.pair.clear();
                return Some(if id == 8 { "deny" } else { "allow" });
            }
            _ => {}
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reset_clears_link_and_request() {
        let mut m = Model::default();
        assert_eq!(m.action(5), Some("start"));
        assert_eq!(m.action(5), None);
        m.receive("url:https://example.test:8443/mcp");
        assert_eq!(m.url, "https://example.test:8443/mcp");
        m.receive("pair:Check 8472");
        assert_eq!(m.action(6), Some("stop"));
        assert!(m.url.is_empty());
        assert_eq!(m.action(9), None);
        m.receive("status:Stopped");
        assert!(!m.active);
    }
    #[test]
    fn pairing_requires_an_active_prompt() {
        let mut m = Model::default();
        assert_eq!(m.action(9), None);
        m.action(3);
        m.receive("pair:Confirm code 1234");
        assert_eq!(m.tab, 0);
        m.action(2);
        assert_eq!(m.tab, 0);
        assert_eq!(m.action(8), Some("deny"));
        assert_eq!(m.action(9), None);
        m.receive("pair:Confirm code 1234");
        m.receive("pair:");
        assert_eq!(m.action(9), None);
        m.receive("pair:Confirm code 4567");
        assert_eq!(m.action(9), Some("allow"));
        assert_eq!(m.action(9), None);
    }
    #[test]
    fn reject_invalid_links_and_bound_logs() {
        let mut m = Model::default();
        for link in [
            "http://localhost:8080/mcp",
            "https://example.test\nmore",
            "",
            "https://example.test\0",
        ] {
            m.receive(&format!("url:{link}"));
            assert!(m.url.is_empty());
        }
        for i in 0..10 {
            m.receive(&format!("log:{i}:ready"));
        }
        assert_eq!(m.recent.len(), 7);
        assert_eq!(m.recent[0], "9:ready");
    }
}
