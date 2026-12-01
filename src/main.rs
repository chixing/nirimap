#![forbid(unsafe_code)]

mod config;
mod config_watcher;
mod ipc;
mod state;
mod ui;

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use async_channel::{Receiver, Sender};
use gtk4::glib;
use gtk4::prelude::*;

use config::Config;
use ipc::StateUpdate;
use state::MinimapState;
use ui::{create_layer_window, MinimapWidget};

const APP_ID: &str = "com.github.nirimap";

/// Pause between batches so bursts of IPC updates coalesce before relayout.
const UPDATE_BATCH_INTERVAL: Duration = Duration::from_millis(50);

/// Backoff bounds for reconnecting to niri's event stream.
const IPC_RECONNECT_MIN: Duration = Duration::from_millis(250);
const IPC_RECONNECT_MAX: Duration = Duration::from_secs(30);

/// How long a connection must last before it counts as healthy and the
/// reconnect backoff resets.
const IPC_CONNECTION_STABLE: Duration = Duration::from_secs(30);

/// Messages for config reload
enum ConfigMessage {
    Reload,
}

fn main() -> Result<()> {
    // Initialize logging
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive(tracing::Level::INFO.into()),
        )
        .init();

    tracing::info!("Starting nirimap");

    // Load configuration
    let config = Config::load()?;
    tracing::info!("Loaded configuration from {:?}", Config::config_path());

    // Create GTK application
    let app = gtk4::Application::builder().application_id(APP_ID).build();

    // Wrap config in Rc<RefCell> for hot reload support
    let config = Rc::new(RefCell::new(config));
    let config_for_activate = config.clone();

    app.connect_activate(move |app| {
        if let Err(e) = activate(app, config_for_activate.clone()) {
            tracing::error!("Failed to activate application: {}", e);
        }
    });

    // Run the application
    let empty: Vec<String> = vec![];
    app.run_with_args(&empty);

    Ok(())
}

/// Stay subscribed to niri's event stream, reconnecting when it drops.
///
/// The event stream is the only source of minimap state. Letting the thread
/// exit on a disconnect leaves the overlay running but frozen on stale
/// windows, with nothing in the log to say why -- so retry instead, and say so
/// each time. `run_event_loop` re-fetches full state on every connection, so a
/// reconnect resyncs the UI on its own.
fn run_ipc_with_reconnect(tx: Sender<StateUpdate>) {
    let mut backoff = IPC_RECONNECT_MIN;

    loop {
        let ui_gone = Arc::new(AtomicBool::new(false));
        let started = Instant::now();

        let result = {
            let tx = tx.clone();
            let ui_gone = ui_gone.clone();
            ipc::run_event_loop(move |update| {
                if tx.send_blocking(update).is_err() {
                    ui_gone.store(true, Ordering::Relaxed);
                }
            })
        };

        // The receiver is dropped when the UI shuts down; nothing left to feed.
        if ui_gone.load(Ordering::Relaxed) {
            tracing::info!("UI is gone, stopping IPC event loop");
            return;
        }

        match result {
            Ok(()) => tracing::warn!("Niri closed the event stream"),
            Err(e) => tracing::warn!("IPC event loop error: {}", e),
        }

        // A connection that survived a while was healthy; don't punish it with
        // the backoff a rapid reconnect loop has built up.
        if started.elapsed() >= IPC_CONNECTION_STABLE {
            backoff = IPC_RECONNECT_MIN;
        }

        tracing::info!("Reconnecting to niri in {:?}", backoff);
        thread::sleep(backoff);
        backoff = (backoff * 2).min(IPC_RECONNECT_MAX);
    }
}

fn activate(app: &gtk4::Application, config: Rc<RefCell<Config>>) -> Result<()> {
    let state = Rc::new(RefCell::new(MinimapState::new()));
    let minimaps = create_minimaps(app, config.clone(), state.clone())?;
    if minimaps.is_empty() {
        anyhow::bail!("No monitors with niri output names were found");
    }
    let minimaps = MinimapSet::new(app.clone(), config.clone(), state.clone(), minimaps);
    minimaps.watch_monitors()?;

    let (tx, rx) = async_channel::bounded::<StateUpdate>(4096);
    thread::spawn(move || run_ipc_with_reconnect(tx));

    let (config_tx, config_rx) = async_channel::unbounded::<ConfigMessage>();
    let config_path = Config::config_path();
    thread::spawn(move || {
        let on_reload = move || config_tx.send_blocking(ConfigMessage::Reload).is_ok();
        if let Err(e) = config_watcher::watch_config_file(config_path, on_reload) {
            tracing::error!("Config watcher error: {}", e);
        }
    });

    let minimaps_for_updates = minimaps.clone();
    let hold = app.hold();
    glib::spawn_future_local(async move {
        // Keep listening while all outputs are disabled and no windows exist.
        let _hold = hold;
        apply_state_updates(rx, move |update| {
            let list = minimaps_for_updates.widgets();
            apply_state_update(&minimaps_for_updates.state, &list, update);
        })
        .await;
    });

    let minimaps_for_config = minimaps.clone();
    glib::spawn_future_local(async move {
        while let Ok(ConfigMessage::Reload) = config_rx.recv().await {
            match Config::load() {
                Ok(new_config) => {
                    *minimaps_for_config.config.borrow_mut() = new_config;
                    for minimap in minimaps_for_config.widgets().iter() {
                        minimap.refresh_config();
                    }
                    tracing::info!("Configuration reloaded");
                }
                Err(e) => tracing::error!("Failed to reload configuration: {}", e),
            }
        }
    });

    tracing::info!(
        "Created {} nirimap monitor windows",
        minimaps.widgets().len()
    );

    Ok(())
}

/// Every monitor GDK currently knows about, paired with its connector name.
///
/// The name is `None` for a monitor GDK has added but not yet named -- the
/// normal state for the first moment after an output is plugged in or
/// re-enabled. Callers decide whether to wait for it or skip it.
fn live_monitors() -> Result<Vec<(Option<String>, gtk4::gdk::Monitor)>> {
    let display = gtk4::gdk::Display::default().context("Could not get default display")?;
    let monitors = display.monitors();
    let mut live = Vec::new();

    for index in 0..monitors.n_items() {
        let Some(object) = monitors.item(index) else {
            continue;
        };
        let Ok(monitor) = object.downcast::<gtk4::gdk::Monitor>() else {
            tracing::warn!("Display monitor {} is not a GDK monitor, skipping", index);
            continue;
        };
        let output = monitor.connector().map(|connector| connector.to_string());
        live.push((output, monitor));
    }

    Ok(live)
}

/// Build one minimap layer window bound to a single monitor.
fn create_minimap_for_monitor(
    app: &gtk4::Application,
    config: &Rc<RefCell<Config>>,
    state: &Rc<RefCell<MinimapState>>,
    output: String,
    monitor: gtk4::gdk::Monitor,
) -> MinimapWidget {
    let window = create_layer_window(app, &config.borrow(), &monitor);
    let minimap = MinimapWidget::new(config.clone(), state.clone(), output, monitor);
    minimap.set_window(window.clone());
    window.set_child(Some(minimap.widget()));
    window.present();
    let behavior = &config.borrow().behavior;
    if behavior.overview_only || !behavior.always_visible {
        minimap.hide();
    }
    minimap
}

/// Create one minimap layer window for each monitor known to GDK.
fn create_minimaps(
    app: &gtk4::Application,
    config: Rc<RefCell<Config>>,
    state: Rc<RefCell<MinimapState>>,
) -> Result<Vec<MinimapWidget>> {
    let mut minimaps = Vec::new();

    for (index, (output, monitor)) in live_monitors()?.into_iter().enumerate() {
        let Some(output) = output else {
            tracing::warn!(
                "Skipping monitor {} because it has no connector name",
                index
            );
            continue;
        };
        tracing::info!("Created nirimap for output {}", output);
        minimaps.push(create_minimap_for_monitor(
            app, &config, &state, output, monitor,
        ));
    }

    Ok(minimaps)
}

/// The live set of per-monitor minimaps, kept in sync with GDK's monitor list.
///
/// Each minimap is pinned to one `gdk::Monitor`, and layer-shell binds a
/// surface to its output at creation time. Disabling an output invalidates its
/// monitor, so a surface can never be moved back onto it -- the minimap has to
/// be dropped and rebuilt against the new monitor when the output returns.
#[derive(Clone)]
struct MinimapSet {
    app: gtk4::Application,
    config: Rc<RefCell<Config>>,
    state: Rc<RefCell<MinimapState>>,
    list: Rc<RefCell<Vec<MinimapWidget>>>,
    /// Monitors that arrived without a connector name yet. GDK adds a monitor
    /// to the list before the Wayland output's name event lands, so the first
    /// reconcile after a hotplug usually cannot identify it.
    pending: Rc<RefCell<Vec<gtk4::gdk::Monitor>>>,
}

impl MinimapSet {
    fn new(
        app: gtk4::Application,
        config: Rc<RefCell<Config>>,
        state: Rc<RefCell<MinimapState>>,
        minimaps: Vec<MinimapWidget>,
    ) -> Self {
        Self {
            app,
            config,
            state,
            list: Rc::new(RefCell::new(minimaps)),
            pending: Rc::new(RefCell::new(Vec::new())),
        }
    }

    fn widgets(&self) -> std::cell::Ref<'_, Vec<MinimapWidget>> {
        self.list.borrow()
    }

    /// Reconcile whenever outputs are enabled or disabled.
    fn watch_monitors(&self) -> Result<()> {
        let display = gtk4::gdk::Display::default().context("Could not get default display")?;
        let this = self.clone();
        display
            .monitors()
            .connect_items_changed(move |_, position, removed, added| {
                tracing::info!(
                    "Monitor list changed at {} (-{} +{}), reconciling minimaps",
                    position,
                    removed,
                    added
                );
                this.reconcile();
            });
        Ok(())
    }

    /// Drop minimaps whose output went away, and build one for every output
    /// that doesn't have a live minimap yet.
    fn reconcile(&self) {
        let live = match live_monitors() {
            Ok(live) => live,
            Err(e) => {
                tracing::error!("Could not enumerate monitors: {}", e);
                return;
            }
        };

        // Collected while the list is borrowed, torn down after it is released
        // so GTK signals from destroy() can't re-enter a borrowed list.
        let mut stale = Vec::new();

        {
            let mut current = self.list.borrow_mut();

            current.retain(|minimap| {
                let still_present = live
                    .iter()
                    .any(|(output, _)| output.as_deref() == Some(minimap.output()));
                if !still_present {
                    stale.push(minimap.clone());
                }
                still_present
            });

            // A minimap created while Overview is open must come up visible.
            let overview_open = self.state.borrow().overview_open;

            for (output, monitor) in &live {
                let Some(output) = output else {
                    self.watch_for_connector(monitor);
                    continue;
                };
                if current.iter().any(|m| m.output() == output) {
                    continue;
                }

                let minimap = create_minimap_for_monitor(
                    &self.app,
                    &self.config,
                    &self.state,
                    output.clone(),
                    monitor.clone(),
                );
                minimap.set_overview_open(overview_open);
                minimap.refresh();

                tracing::info!("Created nirimap for output {}", output);
                current.push(minimap);
            }
        }

        for minimap in stale {
            tracing::info!("Removed nirimap for output {}", minimap.output());
            minimap.close();
        }
    }

    /// Reconcile again once a freshly-added monitor learns its connector name.
    ///
    /// `items-changed` fires as soon as GDK appends the monitor, which is
    /// before the compositor has sent the output's name. Reconciling only on
    /// that signal would silently skip every re-enabled output.
    fn watch_for_connector(&self, monitor: &gtk4::gdk::Monitor) {
        let mut pending = self.pending.borrow_mut();
        if pending.iter().any(|m| m == monitor) {
            return;
        }
        pending.push(monitor.clone());
        drop(pending);

        tracing::debug!("Monitor has no connector name yet, waiting for it");

        let this = self.clone();
        monitor.connect_connector_notify(move |monitor| {
            if monitor.connector().is_none() {
                return;
            }
            this.pending.borrow_mut().retain(|m| m != monitor);
            this.reconcile();
        });
    }
}

/// Pass IPC updates to `apply` on the main loop as they arrive, in batches.
/// Returns once the sender is dropped.
async fn apply_state_updates(rx: Receiver<StateUpdate>, mut apply: impl FnMut(StateUpdate)) {
    while let Ok(first) = rx.recv().await {
        for update in drain_state_updates(first, &rx) {
            apply(update);
        }
        glib::timeout_future(UPDATE_BATCH_INTERVAL).await;
    }
}

/// `first` plus everything already queued, with the backlog coalesced.
///
/// Take the queued length at the start of this batch so a busy sender cannot
/// extend the drain indefinitely. Coalescing skips redundant window changes.
fn drain_state_updates(first: StateUpdate, rx: &Receiver<StateUpdate>) -> Vec<StateUpdate> {
    let mut updates = Vec::new();
    let queued = std::iter::from_fn(|| rx.try_recv().ok()).take(rx.len());
    for update in std::iter::once(first).chain(queued) {
        // A full snapshot supersedes everything queued before it.
        if matches!(update, StateUpdate::FullState(_)) {
            updates.clear();
        }
        updates.push(update);
    }
    coalesce_state_updates(updates)
}

/// Collapse a batch of updates so that only the most recent `WindowChanged`
/// per window survives, keeping it at its original position so ordering
/// relative to other updates (layouts, focus, closes) is unchanged.
///
/// Earlier `WindowChanged` events for the same window carry state that the
/// later one fully replaces, so dropping them changes nothing about the final
/// state. Everything else is kept as-is.
fn coalesce_state_updates(updates: Vec<StateUpdate>) -> Vec<StateUpdate> {
    let mut seen_windows = HashSet::new();
    let mut kept = Vec::with_capacity(updates.len());

    for update in updates.into_iter().rev() {
        let keep = match &update {
            StateUpdate::WindowChanged { window, .. } => seen_windows.insert(window.id),
            _ => true,
        };
        if keep {
            kept.push(update);
        }
    }

    kept.reverse();
    kept
}

/// Apply an update to the shared state, then redraw every minimap.
///
/// The state is updated directly rather than through a widget: the minimap
/// list is empty whenever every output is disabled, and dropping updates in
/// that window would leave the state stale for whichever monitor comes back.
fn update_shared_state<T>(
    state: &Rc<RefCell<MinimapState>>,
    minimaps: &[MinimapWidget],
    update: impl FnOnce(&mut MinimapState) -> T,
) -> T {
    let result = update(&mut state.borrow_mut());
    for minimap in minimaps {
        minimap.refresh();
    }
    result
}

fn show_all(minimaps: &[MinimapWidget]) {
    for minimap in minimaps {
        minimap.show();
    }
}

/// Apply a state update to every per-monitor minimap.
fn apply_state_update(
    state: &Rc<RefCell<MinimapState>>,
    minimaps: &[MinimapWidget],
    update: StateUpdate,
) {
    match update {
        StateUpdate::FullState(new_state) => {
            let overview_open = new_state.overview_open;
            update_shared_state(state, minimaps, |state| {
                *state = new_state;
            });
            for minimap in minimaps {
                minimap.set_overview_open(overview_open);
            }
            tracing::debug!("Applied full state update");
        }

        StateUpdate::WindowChanged {
            window,
            workspace_id,
        } => {
            let window_id = window.id;
            let is_focused = window.is_focused;
            let is_floating = window.is_floating;
            let change = update_shared_state(state, minimaps, |state| {
                state.apply_window_change(window, workspace_id)
            });

            // Floating launches are filtered by the minimap's visibility policy.
            if change.on_active_workspace && change.is_new {
                for minimap in minimaps {
                    minimap.show_for_new_window(is_floating);
                }
                tracing::debug!(
                    "New window {} opened (focused: {}, floating: {})",
                    window_id,
                    is_focused,
                    is_floating
                );
            } else {
                tracing::debug!("Window {} updated (focused: {})", window_id, is_focused);
            }
        }

        StateUpdate::WindowClosed(window_id) => {
            update_shared_state(state, minimaps, |state| {
                state.remove_window(window_id);
            });
            tracing::debug!("Window {} closed", window_id);
        }

        StateUpdate::FocusChanged(window_id) => {
            update_shared_state(state, minimaps, |state| {
                state.set_focused_window(window_id);
            });
            // Show the minimap only if focus changed to a different window
            for minimap in minimaps {
                minimap.show_on_focus_change(window_id);
            }
            tracing::debug!("Focus changed to {:?}", window_id);
        }

        StateUpdate::OverviewChanged(is_open) => {
            update_shared_state(state, minimaps, |state| {
                state.overview_open = is_open;
            });
            for minimap in minimaps {
                minimap.set_overview_open(is_open);
            }
            tracing::debug!("Overview {}", if is_open { "opened" } else { "closed" });
        }

        StateUpdate::WorkspaceActivated { id, focused } => {
            if focused {
                update_shared_state(state, minimaps, |state| {
                    state.set_active_workspace(id);
                });
            } else {
                for minimap in minimaps {
                    minimap.refresh();
                }
            }
            // Show the minimap when workspace changes (will auto-hide if configured)
            show_all(minimaps);
            if focused {
                tracing::debug!("Workspace {} activated", id);
            }
        }

        StateUpdate::WorkspacesChanged(workspaces) => {
            update_shared_state(state, minimaps, |state| {
                state.replace_workspace_metadata(&workspaces);
            });
            tracing::debug!("Workspaces changed ({} total)", workspaces.len());
        }

        StateUpdate::WorkspaceActiveWindowChanged {
            workspace_id,
            active_window_id,
        } => {
            update_shared_state(state, minimaps, |state| {
                state.set_workspace_active_window(workspace_id, active_window_id);
            });
            tracing::debug!(
                "Workspace {} active window -> {:?}",
                workspace_id,
                active_window_id
            );
        }

        StateUpdate::LayoutsChanged(layouts) => {
            update_shared_state(state, minimaps, |state| {
                state.apply_layouts(&layouts);
            });
            // Show the minimap when layouts change (window resize, move, etc.)
            show_all(minimaps);
            tracing::debug!("Window layouts changed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use state::Window;

    fn window_changed(id: u64, title: &str) -> StateUpdate {
        StateUpdate::WindowChanged {
            window: Window {
                id,
                pos: None,
                size: (100.0, 100.0),
                column_index: 0,
                window_index: 0,
                is_focused: false,
                is_floating: false,
                title: Some(title.to_string()),
                app_id: None,
            },
            workspace_id: Some(1),
        }
    }

    fn window_title(update: &StateUpdate) -> Option<&str> {
        match update {
            StateUpdate::WindowChanged { window, .. } => window.title.as_deref(),
            _ => None,
        }
    }

    #[test]
    fn test_coalesce_keeps_only_latest_change_per_window() {
        // Simulates a client spamming title changes: 1000 updates for one window
        let updates: Vec<StateUpdate> = (0..1000)
            .map(|i| window_changed(7, &format!("title {}", i)))
            .collect();

        let kept = coalesce_state_updates(updates);

        assert_eq!(kept.len(), 1);
        assert_eq!(window_title(&kept[0]), Some("title 999"));
    }

    #[test]
    fn test_coalesce_preserves_order_and_other_updates() {
        let updates = vec![
            window_changed(1, "a1"),
            StateUpdate::FocusChanged(Some(1)),
            window_changed(2, "b1"),
            window_changed(1, "a2"),
            StateUpdate::WindowClosed(2),
            StateUpdate::FocusChanged(Some(3)),
        ];

        let kept = coalesce_state_updates(updates);

        // Window 1's first change is dropped; everything else stays in order.
        assert_eq!(kept.len(), 5);
        assert!(matches!(kept[0], StateUpdate::FocusChanged(Some(1))));
        assert_eq!(window_title(&kept[1]), Some("b1"));
        assert_eq!(window_title(&kept[2]), Some("a2"));
        assert!(matches!(kept[3], StateUpdate::WindowClosed(2)));
        assert!(matches!(kept[4], StateUpdate::FocusChanged(Some(3))));
    }

    #[test]
    fn test_drain_full_state_supersedes_earlier_updates() {
        let (tx, rx) = async_channel::unbounded();
        tx.send_blocking(StateUpdate::WindowClosed(9)).unwrap();
        tx.send_blocking(StateUpdate::FullState(state::MinimapState::new()))
            .unwrap();
        tx.send_blocking(window_changed(2, "fresh")).unwrap();

        let kept = drain_state_updates(window_changed(1, "stale"), &rx);

        assert_eq!(kept.len(), 2);
        assert!(matches!(kept[0], StateUpdate::FullState(_)));
        assert_eq!(window_title(&kept[1]), Some("fresh"));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn test_apply_state_updates_applies_first_at_once_then_batches() {
        use std::time::Instant;

        fn describe(update: &StateUpdate) -> String {
            match update {
                StateUpdate::WindowClosed(id) => format!("closed {id}"),
                other => window_title(other).unwrap_or("?").to_string(),
            }
        }

        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                let (tx, rx) = async_channel::unbounded();
                let applied = Rc::new(RefCell::new(Vec::new()));
                let applied_in_loop = applied.clone();
                let handle = glib::spawn_future_local(apply_state_updates(rx, move |update| {
                    applied_in_loop
                        .borrow_mut()
                        .push((describe(&update), Instant::now()));
                }));

                let iterate_until = |count: usize| {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while applied.borrow().len() < count {
                        assert!(Instant::now() < deadline, "timed out");
                        context.iteration(true);
                    }
                };

                tx.send_blocking(window_changed(1, "a")).unwrap();
                iterate_until(1);

                // A burst during the batch interval is applied as one coalesced batch.
                tx.send_blocking(window_changed(1, "b")).unwrap();
                tx.send_blocking(window_changed(1, "c")).unwrap();
                tx.send_blocking(StateUpdate::WindowClosed(5)).unwrap();
                iterate_until(3);

                drop(tx);
                context.block_on(handle).unwrap();

                let applied = applied.borrow();
                let names: Vec<&str> = applied.iter().map(|(name, _)| name.as_str()).collect();
                assert_eq!(names, ["a", "c", "closed 5"]);
                // Allow for timer granularity; glib timeouts never fire early.
                assert!(applied[1].1 - applied[0].1 >= Duration::from_millis(40));
            })
            .unwrap();
    }

    #[test]
    fn test_drain_with_empty_backlog_returns_first() {
        let (_tx, rx) = async_channel::unbounded();

        let kept = drain_state_updates(StateUpdate::WindowClosed(3), &rx);

        assert_eq!(kept.len(), 1);
        assert!(matches!(kept[0], StateUpdate::WindowClosed(3)));
    }

    #[test]
    fn test_drain_coalesces_first_with_backlog() {
        let (tx, rx) = async_channel::unbounded();
        tx.send_blocking(window_changed(1, "newer")).unwrap();

        let kept = drain_state_updates(window_changed(1, "older"), &rx);

        assert_eq!(kept.len(), 1);
        assert_eq!(window_title(&kept[0]), Some("newer"));
    }

    #[test]
    fn test_coalescing_keeps_overview_transitions() {
        let kept = coalesce_state_updates(vec![
            window_changed(1, "before"),
            StateUpdate::OverviewChanged(true),
            window_changed(1, "during"),
            StateUpdate::OverviewChanged(false),
        ]);
        assert_eq!(kept.len(), 3);
        assert!(matches!(kept[0], StateUpdate::OverviewChanged(true)));
        assert_eq!(window_title(&kept[1]), Some("during"));
        assert!(matches!(kept[2], StateUpdate::OverviewChanged(false)));
    }

    #[test]
    fn test_reconnect_snapshot_updates_shared_state_without_monitors() {
        let state = Rc::new(RefCell::new(MinimapState::new()));
        let (tx, rx) = async_channel::unbounded();
        tx.send_blocking(StateUpdate::FullState(MinimapState::new()))
            .unwrap();
        tx.send_blocking(StateUpdate::OverviewChanged(true))
            .unwrap();
        tx.send_blocking(window_changed(1, "fresh")).unwrap();
        tx.send_blocking(StateUpdate::FocusChanged(Some(1)))
            .unwrap();

        for update in drain_state_updates(window_changed(9, "stale"), &rx) {
            apply_state_update(&state, &[], update);
        }

        let state = state.borrow();
        assert!(state.find_window(9).is_none());
        assert_eq!(
            state.find_window(1).unwrap().title.as_deref(),
            Some("fresh")
        );
        assert_eq!(state.focused_window_id, Some(1));
        assert!(state.overview_open);
        assert!(rx.try_recv().is_err());
    }

    fn test_ipc_window_layout(
        col: usize,
        win_idx: usize,
        w: f64,
        h: f64,
    ) -> niri_ipc::WindowLayout {
        niri_ipc::WindowLayout {
            pos_in_scrolling_layout: Some((col, win_idx)),
            tile_size: (w, h),
            window_size: (w as i32, h as i32),
            tile_pos_in_workspace_view: None,
            window_offset_in_tile: (0.0, 0.0),
        }
    }

    #[test]
    fn test_layouts_changed_applied_during_overview() {
        let state = Rc::new(RefCell::new(MinimapState::new()));
        let minimaps: Vec<MinimapWidget> = Vec::new();

        // Add two windows in workspace 1, column 1 (1-based from niri)
        let win1 = state::Window {
            id: 1,
            pos: None,
            size: (100.0, 50.0),
            column_index: 0,
            window_index: 0,
            is_focused: false,
            is_floating: false,
            title: None,
            app_id: None,
        };
        let win2 = state::Window {
            id: 2,
            pos: None,
            size: (100.0, 50.0),
            column_index: 0,
            window_index: 1,
            is_focused: false,
            is_floating: false,
            title: None,
            app_id: None,
        };
        apply_state_update(
            &state,
            &minimaps,
            StateUpdate::WindowChanged {
                window: win1,
                workspace_id: Some(1),
            },
        );
        apply_state_update(
            &state,
            &minimaps,
            StateUpdate::WindowChanged {
                window: win2,
                workspace_id: Some(1),
            },
        );

        // Enter Overview mode
        apply_state_update(&state, &minimaps, StateUpdate::OverviewChanged(true));
        assert!(state.borrow().overview_open);

        // Move win2 UP and win1 DOWN (swap vertical positions in column) while in Overview
        let layout_win1 = test_ipc_window_layout(1, 2, 100.0, 60.0);
        let layout_win2 = test_ipc_window_layout(1, 1, 100.0, 40.0);
        apply_state_update(
            &state,
            &minimaps,
            StateUpdate::LayoutsChanged(vec![(1, layout_win1), (2, layout_win2)]),
        );

        let ws = state.borrow().workspaces.get(&1).cloned().unwrap();
        let w1 = ws.windows.get(&1).unwrap();
        let w2 = ws.windows.get(&2).unwrap();

        // win1 should now be at window_index 1, win2 at window_index 0
        assert_eq!(w1.column_index, 0);
        assert_eq!(w1.window_index, 1);
        assert_eq!(w1.size, (100.0, 60.0));

        assert_eq!(w2.column_index, 0);
        assert_eq!(w2.window_index, 0);
        assert_eq!(w2.size, (100.0, 40.0));
    }

    #[test]
    fn test_window_changed_workspace_move_and_none() {
        let state = Rc::new(RefCell::new(MinimapState::new()));
        let minimaps: Vec<MinimapWidget> = Vec::new();

        let win = state::Window {
            id: 10,
            pos: None,
            size: (100.0, 100.0),
            column_index: 0,
            window_index: 0,
            is_focused: false,
            is_floating: false,
            title: None,
            app_id: None,
        };

        // Window appears in workspace 1
        apply_state_update(
            &state,
            &minimaps,
            StateUpdate::WindowChanged {
                window: win.clone(),
                workspace_id: Some(1),
            },
        );
        assert!(state
            .borrow()
            .workspaces
            .get(&1)
            .unwrap()
            .windows
            .contains_key(&10));

        // Window moves to workspace 2
        apply_state_update(
            &state,
            &minimaps,
            StateUpdate::WindowChanged {
                window: win.clone(),
                workspace_id: Some(2),
            },
        );
        assert!(!state
            .borrow()
            .workspaces
            .get(&1)
            .unwrap()
            .windows
            .contains_key(&10));
        assert!(state
            .borrow()
            .workspaces
            .get(&2)
            .unwrap()
            .windows
            .contains_key(&10));

        // Window workspace becomes None (unmapped/removed)
        apply_state_update(
            &state,
            &minimaps,
            StateUpdate::WindowChanged {
                window: win,
                workspace_id: None,
            },
        );
        assert!(!state
            .borrow()
            .workspaces
            .get(&2)
            .unwrap()
            .windows
            .contains_key(&10));
    }
}
