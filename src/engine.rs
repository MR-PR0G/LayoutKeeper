use crate::backend::{CompositorBackend, WindowInfo};
use crate::config::{Config, Mode};
use crate::state::{PersistedState, MAX_PERSISTED_APPS};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::{Duration, Instant};

const MAX_WINDOW_ENTRIES: usize = 500;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineStatus {
    pub running: bool,
    pub paused: bool,
    pub mode: String,
    pub active_window: Option<WindowInfo>,
    pub current_layout: Option<String>,
    pub remembered_windows_count: usize,
    pub remembered_apps_count: usize,
    pub persist_state: bool,
    pub total_focus_events: u64,
    pub total_switches: u64,
    pub uptime_secs: u64,
}

pub struct LayoutKeeperEngine {
    pub config: Config,
    pub window_layouts: HashMap<String, String>,
    pub app_layouts: HashMap<String, String>,
    pub active_window: Option<WindowInfo>,
    pub current_layout: Option<String>,
    pub last_non_terminal_layout: Option<String>,
    pub is_paused: bool,
    pub started_at: Instant,
    pub last_switch_at: Option<Instant>,
    pub state_dirty: bool,
    pub total_focus_events: u64,
    pub total_layout_switches: u64,
}

impl LayoutKeeperEngine {
    pub fn new(config: Config) -> Self {
        let mut engine = Self {
            config,
            window_layouts: HashMap::new(),
            app_layouts: HashMap::new(),
            active_window: None,
            current_layout: None,
            last_non_terminal_layout: None,
            is_paused: false,
            started_at: Instant::now(),
            last_switch_at: None,
            state_dirty: false,
            total_focus_events: 0,
            total_layout_switches: 0,
        };
        if engine.config.general.persist_state {
            engine.load_persisted_state();
        }
        engine
    }

    pub fn load_persisted_state(&mut self) {
        let state = PersistedState::load();
        self.app_layouts = state.app_layouts;
        self.last_non_terminal_layout = state.last_non_terminal_layout;
    }

    pub fn flush_state(&mut self) {
        if !self.config.general.persist_state || !self.state_dirty {
            return;
        }
        let state = PersistedState {
            app_layouts: self.app_layouts.clone(),
            last_non_terminal_layout: self.last_non_terminal_layout.clone(),
        };
        if state.save().is_ok() {
            self.state_dirty = false;
        }
    }

    fn record_window_layout(&mut self, w_key: String, a_key: String, layout: String, is_terminal: bool) {
        if self.window_layouts.len() >= MAX_WINDOW_ENTRIES && !self.window_layouts.contains_key(&w_key) {
            self.window_layouts.clear();
        }
        if self.app_layouts.len() >= MAX_PERSISTED_APPS && !self.app_layouts.contains_key(&a_key) {
            self.app_layouts.clear();
        }

        let app_changed = self.app_layouts.get(&a_key) != Some(&layout);
        self.window_layouts.insert(w_key, layout.clone());
        self.app_layouts.insert(a_key, layout.clone());

        if !is_terminal {
            if self.last_non_terminal_layout.as_ref() != Some(&layout) {
                self.state_dirty = true;
            }
            self.last_non_terminal_layout = Some(layout);
        }
        if app_changed {
            self.state_dirty = true;
        }
    }

    pub fn status(&self) -> EngineStatus {
        EngineStatus {
            running: true,
            paused: self.is_paused,
            mode: self.config.general.mode.to_string(),
            active_window: self.active_window.clone(),
            current_layout: self.current_layout.clone(),
            remembered_windows_count: self.window_layouts.len(),
            remembered_apps_count: self.app_layouts.len(),
            persist_state: self.config.general.persist_state,
            total_focus_events: self.total_focus_events,
            total_switches: self.total_layout_switches,
            uptime_secs: self.started_at.elapsed().as_secs(),
        }
    }

    fn win_key(&self, win: &WindowInfo) -> String {
        if self.config.general.remember_per_window_id && !win.id.is_empty() {
            format!("win:{}", win.id)
        } else {
            format!("app:{}", win.app_id.to_lowercase())
        }
    }

    fn app_key(&self, win: &WindowInfo) -> String {
        format!("app:{}", win.app_id.to_lowercase())
    }

    pub fn on_focus_change(
        &mut self,
        new_window: WindowInfo,
        backend: &mut dyn CompositorBackend,
    ) {
        if self.is_paused {
            return;
        }

        // Ignore empty windows
        if new_window.id.is_empty() && new_window.app_id.is_empty() {
            return;
        }

        // Avoid re-processing same window focus
        if let Some(active) = &self.active_window {
            if active.id == new_window.id && active.app_id == new_window.app_id {
                return;
            }
        }

        if self.config.general.debug {
            eprintln!(
                "[LayoutKeeper] Focus changed: [{}] {} ('{}')",
                new_window.id, new_window.app_id, new_window.title
            );
        }

        // 1. Ensure current_layout is known
        if self.current_layout.is_none() {
            self.current_layout = backend.get_current_layout();
        }

        // 2. Save previous window layout
        if let Some(prev) = &self.active_window.clone() {
            if !self.config.is_ignored(&prev.app_id) {
                if let Some(layout) = self.current_layout.clone() {
                    let w_key = self.win_key(prev);
                    let a_key = self.app_key(prev);
                    let is_prev_term = self.config.is_terminal(&prev.app_id);
                    self.record_window_layout(w_key, a_key, layout, is_prev_term);
                }
            }
        }

        // 3. Immediately update active_window so any subsequent layout events belong to new_window
        self.active_window = Some(new_window.clone());
        self.total_focus_events += 1;

        // Check if new window is ignored
        if self.config.is_ignored(&new_window.app_id) {
            if self.config.general.debug {
                eprintln!(
                    "[LayoutKeeper] Window '{}' is in ignored list. Bypassing switch.",
                    new_window.app_id
                );
            }
            return;
        }

        // 4. Determine target layout for new window
        let target_layout = self.determine_target_layout(&new_window);

        if let Some(target) = target_layout {
            let w_key = self.win_key(&new_window);
            let a_key = self.app_key(&new_window);
            let is_new_term = self.config.is_terminal(&new_window.app_id);
            let is_unseen_window = !self.window_layouts.contains_key(&w_key);

            let needs_switch = match &self.current_layout {
                Some(curr) => curr != &target,
                None => true,
            };

            let mut applied = !needs_switch;
            if needs_switch {
                // Never debounce a brand-new terminal opening so it switches to English immediately.
                let debounced = if is_new_term && is_unseen_window {
                    false
                } else if self.config.general.debounce_ms > 0 {
                    self.last_switch_at
                        .map(|t| t.elapsed() < Duration::from_millis(self.config.general.debounce_ms))
                        .unwrap_or(false)
                } else {
                    false
                };

                if !debounced {
                    if self.config.general.debug {
                        eprintln!(
                            "[LayoutKeeper] Setting layout for [{}] {} to '{}'",
                            new_window.id, new_window.app_id, target
                        );
                    }
                    if backend.set_layout(&target) {
                        self.current_layout = Some(target.clone());
                        self.last_switch_at = Some(Instant::now());
                        self.total_layout_switches += 1;
                        applied = true;
                    }
                }
            }

            // Only record target layout if it actually matches the active compositor layout.
            if applied {
                self.record_window_layout(w_key, a_key, target, is_new_term);
            }
        }
    }

    fn determine_target_layout(&self, win: &WindowInfo) -> Option<String> {
        // 1. Explicit Enforced Layout Rule
        if let Some(enforced) = self.config.get_enforced_layout(&win.app_id) {
            return Some(enforced.clone());
        }

        let is_term = self.config.is_terminal(&win.app_id);

        match self.config.general.mode {
            Mode::TerminalFocus => {
                if is_term {
                    Some(self.config.terminals.us_layout.clone())
                } else {
                    // Leaving terminal: restore last non-terminal layout
                    self.last_non_terminal_layout.clone()
                }
            }
            Mode::Hybrid => {
                if is_term {
                    Some(self.config.terminals.us_layout.clone())
                } else {
                    // Per-window layout memory
                    self.resolve_saved_or_default(win)
                }
            }
            Mode::PerWindow => {
                let w_key = self.win_key(win);
                if let Some(saved) = self.window_layouts.get(&w_key) {
                    return Some(saved.clone());
                }

                // Newly opened terminal windows always start in English (us_layout)
                if is_term {
                    return Some(self.config.terminals.us_layout.clone());
                }

                let a_key = self.app_key(win);
                if let Some(saved_app) = self.app_layouts.get(&a_key) {
                    return Some(saved_app.clone());
                }

                self.resolve_saved_or_default(win)
            }
        }
    }

    fn resolve_saved_or_default(&self, win: &WindowInfo) -> Option<String> {
        let w_key = self.win_key(win);
        if let Some(saved) = self.window_layouts.get(&w_key) {
            return Some(saved.clone());
        }

        let a_key = self.app_key(win);
        if let Some(saved_app) = self.app_layouts.get(&a_key) {
            return Some(saved_app.clone());
        }

        // New window without prior layout: check default_layout
        let def = self.config.general.default_layout.trim();
        if !def.is_empty() && !def.eq_ignore_ascii_case("auto") {
            Some(def.to_string())
        } else {
            None
        }
    }

    pub fn on_layout_change(&mut self, new_layout: String) {
        if self.config.general.debug {
            eprintln!("[LayoutKeeper] Active layout changed to: {}", new_layout);
        }

        self.current_layout = Some(new_layout.clone());

        if let Some(active) = self.active_window.clone() {
            if !self.config.is_ignored(&active.app_id) {
                let w_key = self.win_key(&active);
                let a_key = self.app_key(&active);
                let is_term = self.config.is_terminal(&active.app_id);
                self.record_window_layout(w_key, a_key, new_layout, is_term);
            }
        }
    }

    pub fn on_window_close(&mut self, window_id: &str) {
        let key = format!("win:{window_id}");
        self.window_layouts.remove(&key);
    }

    pub fn set_mode(&mut self, mode: Mode) {
        self.config.general.mode = mode;
        let _ = self.config.save();
    }

    pub fn toggle_paused(&mut self) -> bool {
        self.is_paused = !self.is_paused;
        self.is_paused
    }

    pub fn clear_memory(&mut self) {
        self.window_layouts.clear();
        self.app_layouts.clear();
        self.last_non_terminal_layout = None;
        self.state_dirty = false;
        PersistedState::clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::EnvironmentInfo;

    struct MockBackend {
        layout: String,
    }

    impl CompositorBackend for MockBackend {
        fn name(&self) -> &'static str {
            "Mock"
        }
        fn environment_info(&self) -> EnvironmentInfo {
            EnvironmentInfo {
                display_server: "Test".to_string(),
                compositor: "Mock".to_string(),
                layout_tool: "mock".to_string(),
            }
        }
        fn get_current_window(&mut self) -> Option<WindowInfo> {
            None
        }
        fn get_current_layout(&mut self) -> Option<String> {
            Some(self.layout.clone())
        }
        fn set_layout(&mut self, layout: &str) -> bool {
            self.layout = layout.to_string();
            true
        }
        fn get_available_layouts(&mut self) -> Vec<String> {
            vec!["0".to_string(), "1".to_string()]
        }
        fn start_event_loop(
            &mut self,
            _engine: std::sync::Arc<std::sync::Mutex<LayoutKeeperEngine>>,
            _stop_rx: std::sync::mpsc::Receiver<()>,
        ) {
        }
    }

    fn test_config() -> Config {
        let mut cfg = Config::default();
        cfg.general.persist_state = false;
        cfg.general.debounce_ms = 0;
        cfg
    }

    #[test]
    fn ignored_wildcard_matches_steam_games() {
        let cfg = test_config();
        assert!(cfg.is_ignored("steam_app_730"));
        assert!(cfg.is_ignored("steam_app_123456"));
        assert!(cfg.is_ignored("Steam"));
        assert!(!cfg.is_ignored("firefox-esr"));
    }

    #[test]
    fn new_terminal_always_starts_in_english() {
        let cfg = test_config();
        let mut engine = LayoutKeeperEngine::new(cfg);
        let mut backend = MockBackend {
            layout: "1".to_string(),
        };

        // Focus first terminal and manually switch it to Persian ("1")
        let term1 = WindowInfo {
            id: "1".to_string(),
            app_id: "kitty".to_string(),
            title: "t1".to_string(),
        };
        engine.on_focus_change(term1, &mut backend);
        assert_eq!(backend.layout, "0");
        engine.on_layout_change("1".to_string());

        // Focus a second NEW terminal -> must still start in English ("0")
        let term2 = WindowInfo {
            id: "2".to_string(),
            app_id: "kitty".to_string(),
            title: "t2".to_string(),
        };
        engine.on_focus_change(term2, &mut backend);
        assert_eq!(backend.layout, "0");
    }

    #[test]
    fn memory_tables_are_bounded() {
        let cfg = test_config();
        let mut engine = LayoutKeeperEngine::new(cfg);
        for i in 0..600 {
            engine.record_window_layout(
                format!("win:{i}"),
                format!("app:app{i}"),
                "0".to_string(),
                false,
            );
        }
        assert!(engine.window_layouts.len() <= MAX_WINDOW_ENTRIES);
        assert!(engine.app_layouts.len() <= MAX_PERSISTED_APPS);
    }

    #[test]
    fn new_terminal_bypasses_debounce_and_switches_immediately() {
        let mut cfg = test_config();
        cfg.general.debounce_ms = 500;
        let mut engine = LayoutKeeperEngine::new(cfg);
        let mut backend = MockBackend {
            layout: "1".to_string(),
        };

        // Simulate switching to Firefox (Persian) and triggering last_switch_at
        let browser = WindowInfo {
            id: "10".to_string(),
            app_id: "firefox-esr".to_string(),
            title: "Firefox".to_string(),
        };
        engine.on_focus_change(browser, &mut backend);
        engine.on_layout_change("1".to_string());
        engine.last_switch_at = Some(Instant::now());

        // Immediately open a brand-new terminal while layout is Persian ("1")
        let term = WindowInfo {
            id: "42".to_string(),
            app_id: "kitty".to_string(),
            title: "~".to_string(),
        };
        engine.on_focus_change(term, &mut backend);
        assert_eq!(backend.layout, "0");
        assert_eq!(engine.current_layout.as_deref(), Some("0"));
    }
}
