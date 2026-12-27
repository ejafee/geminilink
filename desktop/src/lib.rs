use std::collections::VecDeque;

#[cfg(windows)]
mod native;
#[cfg(windows)]
pub use native::run;

#[derive(Default)]
struct Model {
    tab: usize,
    active: bool,
    stopping: bool,
    status: String,
    url: String,
    setup: String,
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
            "setup" if self.active && !self.stopping => {
                if let Some(node) = value.strip_prefix("https://login.tailscale.com/f/funnel?node=")
                {
                    if !node.is_empty() && node.bytes().all(|b| b.is_ascii_alphanumeric()) {
                        self.setup = value.to_owned();
                    }
                }
            }
            "status" => {
                self.status = value.to_owned();
                if ["stopped", "error", "failed", "offline"]
                    .iter()
                    .any(|s| value.to_ascii_lowercase().starts_with(s))
                {
                    self.active = false;
                    self.stopping = false;
                    self.pair.clear();
                    self.url.clear();
                    self.notice.clear();
                }
            }
            "url" if self.active && !self.stopping => {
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
            "pair" if self.active && !self.stopping => {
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
                self.setup.clear();
                self.status = "Starting…".into();
                self.notice.clear();
                return Some("start");
            }
            6 if self.active && !self.stopping => {
                self.stopping = true;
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
    fn setup_link_is_separate_from_mcp_and_clears_on_retry() {
        let mut m = Model::default();
        m.action(5);
        m.receive("setup:https://other.example/f/funnel?node=node");
        assert!(m.setup.is_empty());
        m.receive("setup:https://login.tailscale.com/f/funnel?node=n123");
        m.receive("status:Error. Enable Funnel first.");
        assert!(m.setup.ends_with("n123") && m.url.is_empty());
        m.action(5);
        assert!(m.setup.is_empty());
    }
    #[test]
    fn stale_events_cannot_reopen_the_pair_prompt_after_stop() {
        let mut m = Model::default();
        m.action(5);
        m.action(6);
        for state in ["status:Stopping", "status:Stopped", "status:Error starting"] {
            m.receive(state);
            m.receive("url:https://example.test/mcp");
            m.receive("pair:Expired 123456");
            assert!(m.url.is_empty());
            assert!(m.pair.is_empty());
            assert_eq!(m.action(9), None);
        }
        assert_eq!(m.action(5), Some("start"));
    }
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
        m.action(5);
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
        m.action(5);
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
