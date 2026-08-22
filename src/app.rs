use crate::{
    action::Action,
    components::Component,
    config::Config,
    dashboard::Dashboard,
    http,
    tui::{
        Event,
        Tui,
    },
};
use chrono::{
    DateTime,
    Local,
};
use color_eyre::Result;
use crossterm::event::{
    KeyEvent,
    KeyModifiers,
};
use ratatui::prelude::Rect;
use serde::{
    Deserialize,
    Serialize,
};
use tokio::sync::mpsc;
use tracing::{
    debug,
    error,
};

pub struct App {
    config: Config,
    tick_rate: f64,
    frame_rate: f64,
    dashboard: Dashboard,
    should_quit: bool,
    should_suspend: bool,
    needs_render: bool,
    mode: Mode,
    last_tick_key_events: Vec<KeyEvent>,
    action_tx: mpsc::UnboundedSender<Action>,
    action_rx: mpsc::UnboundedReceiver<Action>,
}

#[derive(Default, Debug, Copy, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Mode {
    #[default]
    Home,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum LoadingStatus {
    #[default]
    NotStarted,
    Loading,
    Loaded,
    Error(String),
}

impl LoadingStatus {
    pub fn from_report(prefix: &str, err: &color_eyre::Report) -> Self {
        error!("{prefix}: {err:#}");
        Self::Error(format!("{err}"))
    }

    pub fn from_msg(prefix: &str, msg: impl Into<String>) -> Self {
        let msg = msg.into();
        error!("{prefix}: {msg}");
        Self::Error(msg)
    }

    pub fn is_fetch_due(
        &self,
        now: DateTime<Local>,
        last_updated_at: Option<DateTime<Local>>,
        refetch_after_mins: Option<i64>,
        retry_after_mins: i64,
    ) -> bool {
        let is_stale = |mins: i64| {
            last_updated_at.is_none_or(|last| now.signed_duration_since(last).num_minutes() >= mins)
        };
        match self {
            Self::NotStarted => true,
            Self::Loading => false,
            Self::Loaded => refetch_after_mins.is_some_and(is_stale),
            Self::Error(_) => is_stale(retry_after_mins),
        }
    }

    pub fn begin_fetch_if_due(
        &mut self,
        now: DateTime<Local>,
        last_updated_at: Option<DateTime<Local>>,
        refetch_after_mins: Option<i64>,
        retry_after_mins: i64,
    ) -> bool {
        if !self.is_fetch_due(now, last_updated_at, refetch_after_mins, retry_after_mins) {
            return false;
        }
        *self = Self::Loading;
        true
    }
}

impl App {
    pub fn new(tick_rate: f64, frame_rate: f64) -> Result<Self> {
        let (action_tx, action_rx) = mpsc::unbounded_channel();
        let client = http::shared_client()?;
        Ok(Self {
            tick_rate,
            frame_rate,
            dashboard: Dashboard::new(client),
            should_quit: false,
            should_suspend: false,
            needs_render: true,
            config: Config::new()?,
            mode: Mode::Home,
            last_tick_key_events: Vec::new(),
            action_tx,
            action_rx,
        })
    }

    pub async fn run(&mut self) -> Result<()> {
        let mut tui = Tui::new()?
            // .mouse(true) // uncomment this line to enable mouse support
            .tick_rate(self.tick_rate)
            .frame_rate(self.frame_rate);
        tui.enter()?;

        self.dashboard
            .register_action_handler(self.action_tx.clone())?;
        self.dashboard
            .register_config_handler(self.config.clone())?;
        self.dashboard.init(tui.size()?)?;

        let action_tx = self.action_tx.clone();
        loop {
            self.handle_events(&mut tui).await?;
            self.handle_actions(&mut tui)?;

            if self.should_suspend {
                tui.suspend()?;
                action_tx.send(Action::Resume)?;
                action_tx.send(Action::ClearScreen)?;
                // tui.mouse(true);
                tui.enter()?;
            } else if self.should_quit {
                tui.stop()?;
                break;
            }
        }
        tui.exit()?;
        Ok(())
    }

    async fn handle_events(&mut self, tui: &mut Tui) -> Result<()> {
        let Some(event) = tui.next_event().await else {
            return Ok(());
        };
        let action_tx = self.action_tx.clone();
        self.needs_render |= marks_frame_dirty(&event);

        match event {
            Event::Quit => action_tx.send(Action::Quit)?,
            Event::Tick => action_tx.send(Action::Tick)?,
            Event::Render => action_tx.send(Action::Render)?,
            Event::Resize(x, y) => action_tx.send(Action::Resize(x, y))?,
            Event::Key(key)
                if should_dispatch_global_keymap(self.dashboard.is_capturing_input(), &key) =>
            {
                self.handle_key_event(key)?;
            }
            _ => {}
        }

        if let Some(action) = self.dashboard.handle_events(Some(event))? {
            action_tx.send(action)?;
        }
        Ok(())
    }

    fn handle_key_event(&mut self, key: KeyEvent) -> Result<()> {
        let action_tx = self.action_tx.clone();
        let Some(keymap) = self.config.keybindings.get(&self.mode) else {
            return Ok(());
        };

        match keymap.get(&vec![key]) {
            Some(action) => {
                action_tx.send(action.clone())?;
            }
            _ => {
                // If the key was not handled as a single key action,
                // then consider it for multi-key combinations.
                self.last_tick_key_events.push(key);

                // Check for multi-key combinations
                if let Some(action) = keymap.get(&self.last_tick_key_events) {
                    action_tx.send(action.clone())?;
                }
            }
        }
        Ok(())
    }

    fn handle_actions(&mut self, tui: &mut Tui) -> Result<()> {
        while let Ok(action) = self.action_rx.try_recv() {
            if action != Action::Tick && action != Action::Render {
                debug!("{action:?}");
            }

            match action {
                Action::Tick => {
                    self.last_tick_key_events.drain(..);
                }
                Action::Quit => self.should_quit = true,
                Action::Suspend => self.should_suspend = true,
                Action::Resume => self.should_suspend = false,
                Action::ClearScreen => {
                    tui.terminal.clear()?;
                    self.needs_render = true;
                }
                Action::Resize(w, h) => self.handle_resize(tui, w, h)?,
                Action::Render => self.render_if_dirty(tui)?,
                Action::Error(ref msg) => {
                    error!("{msg}");
                }
                _ => {}
            }

            if let Some(action) = self.dashboard.update(action.clone())? {
                self.action_tx.send(action)?;
            }
        }
        Ok(())
    }

    fn handle_resize(&mut self, tui: &mut Tui, w: u16, h: u16) -> Result<()> {
        tui.resize(Rect::new(0, 0, w, h))?;
        self.render(tui)?;
        Ok(())
    }

    /// Draw only when something has changed since the last frame.
    ///
    /// `Action::Render` arrives at the frame rate (60/sec by default), but the
    /// dashboard's content changes at most once per tick, so drawing on every
    /// frame slot burns CPU rebuilding a frame that diffs to nothing.
    fn render_if_dirty(&mut self, tui: &mut Tui) -> Result<()> {
        if !self.needs_render {
            return Ok(());
        }
        self.render(tui)
    }

    fn render(&mut self, tui: &mut Tui) -> Result<()> {
        self.needs_render = false;
        tui.draw(|frame| {
            let is_too_narrow = (frame.area().width as f64) < 20.0;
            if is_too_narrow {
                return;
            }

            if let Err(err) = self.dashboard.draw(frame, frame.area()) {
                let _ = self
                    .action_tx
                    .send(Action::Error(format!("Failed to draw: {err}")));
            }
        })?;
        Ok(())
    }
}

/// Whether an event can change what is on screen, i.e. schedules a redraw.
///
/// `Render` is only the frame clock. Everything else either mutates widget
/// state (`Tick` advances the clock and hands finished fetches to the widgets)
/// or comes from the user, so it dirties the frame.
fn marks_frame_dirty(event: &Event) -> bool {
    !matches!(event, Event::Render)
}

/// Whether a key should run the config keymap.
///
/// While a widget is capturing text input, only Control/Alt chords apply —
/// otherwise typing `q` would Quit via the global `<q>` binding.
fn should_dispatch_global_keymap(capturing_input: bool, key: &KeyEvent) -> bool {
    if !capturing_input {
        return true;
    }
    key.modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

#[cfg(test)]
#[path = "tests/loading_status.rs"]
mod loading_status_tests;

#[cfg(test)]
#[path = "tests/app.rs"]
mod tests;
