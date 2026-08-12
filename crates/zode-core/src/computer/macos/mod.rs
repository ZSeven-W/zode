//! macOS computer-use backend: accessibility tree read/write (`ax.rs`),
//! input injection (`input.rs`), screen capture (`screenshot.rs`), and TCC
//! permission checks (`permissions.rs`), wired into the [`ComputerBackend`]
//! trait. Not exercised by CI — see `tests/computer_it.rs` for the
//! `#[ignore]`d, `ZODE_COMPUTER_IT=1`-gated real-desktop integration test.

mod ax;
mod input;
mod permissions;
mod screenshot;

// Re-exported for the crate-level `permission_status()` query the desktop
// Settings page (`SettingsCategory::ComputerUse`) uses to render live grant
// state — kept separate from `ComputerBackend`'s own inline checks, which
// need the `PermissionPending` error path, not a plain bool.
pub use permissions::{accessibility_trusted, screen_recording_trusted};

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex as StdMutex, OnceLock};

use async_trait::async_trait;

use ax::CachedElement;

use super::backend::{ActTarget, AppInfo, AppState, ComputerBackend, ComputerError, Screenshot};

const ACCESSIBILITY_PENDING: &str =
    "Accessibility permission not granted. Open System Settings → Privacy & Security → \
     Accessibility and enable it for zode.";
const SCREEN_RECORDING_PENDING: &str =
    "Screen Recording permission not granted. Open System Settings → Privacy & Security → \
     Screen Recording and enable it for zode.";

/// The most recently read AX tree: which app it belongs to and the flat,
/// ref-ordered element list (index `i` in `elements` is ref `i + 1`).
#[derive(Debug)]
struct TreeCache {
    generation: u64,
    pid: i32,
    bundle_id: String,
    elements: Vec<CachedElement>,
}

#[derive(Debug, Default)]
pub struct MacosBackend {
    generation: AtomicU64,
    tree: StdMutex<Option<TreeCache>>,
}

impl MacosBackend {
    pub fn new() -> Self {
        Self::default()
    }

    fn resolve_pid(&self, app: Option<&str>) -> Result<(i32, String, String), ComputerError> {
        let (pid, name) = match app {
            Some(name) => ax::app_for_name(name)
                .map(|(canonical, pid)| (pid, canonical))
                .ok_or_else(|| ComputerError::NotFound(format!("application not running: {name}"))),
            None => ax::frontmost_app()
                .map(|(name, pid)| (pid, name))
                .ok_or_else(|| ComputerError::NotFound("no frontmost application".into())),
        }?;
        let bundle_id = ax::bundle_id_for_pid(pid).ok_or_else(|| {
            ComputerError::Protocol(
                "target application has no stable bundle identifier (fail closed)".into(),
            )
        })?;
        Ok((pid, name, bundle_id))
    }

    /// Validate `generation` against the cached tree and return the cache.
    /// A poisoned mutex (a prior panic mid-hold) is treated as "no cache" —
    /// safe to fall through to StaleGeneration, since we can't trust a
    /// partially-written cache anyway.
    fn cached(
        &self,
        generation: u64,
    ) -> Result<std::sync::MutexGuard<'_, Option<TreeCache>>, ComputerError> {
        let guard = self.tree.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(cache) if cache.generation == generation => Ok(guard),
            Some(cache) => Err(ComputerError::StaleGeneration {
                current: cache.generation,
            }),
            None => Err(ComputerError::StaleGeneration { current: 0 }),
        }
    }

    /// Resolve a click/drag-endpoint target to a screen point, using the
    /// cached tree for `Element` refs.
    fn resolve_point(cache: &TreeCache, target: &ActTarget) -> Result<(f64, f64), ComputerError> {
        match target {
            ActTarget::Coords { x, y } => Ok((*x, *y)),
            ActTarget::Element(r) => cache
                .elements
                .get(*r as usize - 1)
                .map(|e| e.point)
                .ok_or_else(|| ComputerError::NotFound(format!("no element with ref {r}"))),
        }
    }

    /// Resolve an `Element` target to its live `AXUIElement`, re-derived
    /// from the cached path (see `ax::resolve_path`). Coordinate targets
    /// have no AX element to resolve.
    fn resolve_element(
        cache: &TreeCache,
        target: &ActTarget,
    ) -> Result<
        objc2_core_foundation::CFRetained<objc2_application_services::AXUIElement>,
        ComputerError,
    > {
        match target {
            ActTarget::Coords { .. } => Err(ComputerError::NotFound(
                "this action requires an element ref, not coordinates".into(),
            )),
            ActTarget::Element(r) => {
                let cached = cache
                    .elements
                    .get(*r as usize - 1)
                    .ok_or_else(|| ComputerError::NotFound(format!("no element with ref {r}")))?;
                ax::resolve_path(cache.pid, &cached.path)
            }
        }
    }

    fn require_frontmost(cache: &TreeCache) -> Result<(), ComputerError> {
        Self::require_process_identity(cache)?;
        Self::require_matching_pid(
            cache.pid,
            ax::frontmost_app().map(|(_, pid)| pid),
            "frontmost application",
        )
    }

    fn require_point_owner(cache: &TreeCache, point: (f64, f64)) -> Result<(), ComputerError> {
        Self::require_process_identity(cache)?;
        Self::require_matching_pid(
            cache.pid,
            ax::pid_at_point(point.0, point.1),
            "application under the pointer target",
        )
    }

    fn require_process_identity(cache: &TreeCache) -> Result<(), ComputerError> {
        match ax::bundle_id_for_pid(cache.pid) {
            Some(bundle_id) if bundle_id.eq_ignore_ascii_case(&cache.bundle_id) => Ok(()),
            Some(_) => Err(ComputerError::Protocol(
                "the target pid now belongs to a different application (fail closed)".into(),
            )),
            None => Err(ComputerError::Protocol(
                "cannot verify the target application's bundle identifier (fail closed)".into(),
            )),
        }
    }

    fn require_matching_pid(
        expected: i32,
        actual: Option<i32>,
        context: &str,
    ) -> Result<(), ComputerError> {
        match actual {
            Some(pid) if pid == expected => Ok(()),
            Some(_) => Err(ComputerError::Protocol(format!(
                "{context} differs from the application that produced this generation (fail closed)"
            ))),
            None => Err(ComputerError::Protocol(format!(
                "cannot verify the {context} (fail closed)"
            ))),
        }
    }

    fn action_lock() -> std::sync::MutexGuard<'static, ()> {
        static ACTION_LOCK: OnceLock<StdMutex<()>> = OnceLock::new();
        ACTION_LOCK
            .get_or_init(|| StdMutex::new(()))
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}

#[async_trait]
impl ComputerBackend for MacosBackend {
    async fn app_state(&self, app: Option<&str>) -> Result<AppState, ComputerError> {
        if !permissions::accessibility_trusted() {
            return Err(ComputerError::PermissionPending(
                ACCESSIBILITY_PENDING.into(),
            ));
        }
        let _action = Self::action_lock();
        let (pid, name, bundle_id) = self.resolve_pid(app)?;
        let result = ax::walk_app(pid);
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let element_count = result.elements.len();
        *self.tree.lock().unwrap_or_else(|e| e.into_inner()) = Some(TreeCache {
            generation,
            pid,
            bundle_id,
            elements: result.elements,
        });
        Ok(AppState {
            generation,
            app: name,
            outline: result.outline,
            element_count,
        })
    }

    async fn list_apps(&self) -> Result<Vec<AppInfo>, ComputerError> {
        if !permissions::accessibility_trusted() {
            return Err(ComputerError::PermissionPending(
                ACCESSIBILITY_PENDING.into(),
            ));
        }
        Ok(ax::list_running_apps()
            .into_iter()
            .map(|(name, pid, frontmost)| AppInfo {
                name,
                pid,
                frontmost,
            })
            .collect())
    }

    async fn screenshot(&self) -> Result<Screenshot, ComputerError> {
        if !permissions::screen_recording_trusted() {
            return Err(ComputerError::PermissionPending(
                SCREEN_RECORDING_PENDING.into(),
            ));
        }
        let bytes = screenshot::capture_main_display().await?;
        Ok(Screenshot {
            bytes,
            media_type: "image/jpeg",
        })
    }

    async fn click(&self, generation: u64, target: &ActTarget) -> Result<(), ComputerError> {
        if !permissions::accessibility_trusted() {
            return Err(ComputerError::PermissionPending(
                ACCESSIBILITY_PENDING.into(),
            ));
        }
        let _action = Self::action_lock();
        let cache_guard = self.cached(generation)?;
        let cache = cache_guard.as_ref().expect("checked Some above");
        Self::require_process_identity(cache)?;
        // Prefer AXPress on a resolvable element — it doesn't depend on
        // window focus/z-order the way a synthetic coordinate click does.
        if let Ok(element) = Self::resolve_element(cache, target) {
            if ax::perform_action(&element, "AXPress").is_ok() {
                return Ok(());
            }
        }
        let point = Self::resolve_point(cache, target)?;
        Self::require_point_owner(cache, point)?;
        input::click_at(cache.pid, point.0, point.1)
    }

    async fn type_text(&self, generation: u64, text: &str) -> Result<(), ComputerError> {
        if !permissions::accessibility_trusted() {
            return Err(ComputerError::PermissionPending(
                ACCESSIBILITY_PENDING.into(),
            ));
        }
        let _action = Self::action_lock();
        let cache_guard = self.cached(generation)?;
        let cache = cache_guard.as_ref().expect("checked Some above");
        Self::require_process_identity(cache)?;
        Self::require_frontmost(cache)?;
        let pid = cache.pid;
        input::type_text(pid, text)
    }

    async fn set_value(
        &self,
        generation: u64,
        target: &ActTarget,
        value: &str,
    ) -> Result<(), ComputerError> {
        if !permissions::accessibility_trusted() {
            return Err(ComputerError::PermissionPending(
                ACCESSIBILITY_PENDING.into(),
            ));
        }
        let _action = Self::action_lock();
        let cache_guard = self.cached(generation)?;
        let cache = cache_guard.as_ref().expect("checked Some above");
        Self::require_process_identity(cache)?;
        let element = Self::resolve_element(cache, target)?;
        ax::set_value_string(&element, value)
    }

    async fn key(&self, generation: u64, key: &str) -> Result<(), ComputerError> {
        if !permissions::accessibility_trusted() {
            return Err(ComputerError::PermissionPending(
                ACCESSIBILITY_PENDING.into(),
            ));
        }
        let _action = Self::action_lock();
        let cache_guard = self.cached(generation)?;
        let cache = cache_guard.as_ref().expect("checked Some above");
        Self::require_frontmost(cache)?;
        let pid = cache.pid;
        input::key_press(pid, key)
    }

    async fn scroll(&self, generation: u64, dx: f64, dy: f64) -> Result<(), ComputerError> {
        if !permissions::accessibility_trusted() {
            return Err(ComputerError::PermissionPending(
                ACCESSIBILITY_PENDING.into(),
            ));
        }
        let _action = Self::action_lock();
        let cache_guard = self.cached(generation)?;
        let cache = cache_guard.as_ref().expect("checked Some above");
        Self::require_frontmost(cache)?;
        let point = input::pointer_location()?;
        Self::require_point_owner(cache, point)?;
        let pid = cache.pid;
        input::scroll(pid, dx, dy)
    }

    async fn drag(
        &self,
        generation: u64,
        from: &ActTarget,
        to: &ActTarget,
    ) -> Result<(), ComputerError> {
        if !permissions::accessibility_trusted() {
            return Err(ComputerError::PermissionPending(
                ACCESSIBILITY_PENDING.into(),
            ));
        }
        let _action = Self::action_lock();
        let cache_guard = self.cached(generation)?;
        let cache = cache_guard.as_ref().expect("checked Some above");
        let from_point = Self::resolve_point(cache, from)?;
        let to_point = Self::resolve_point(cache, to)?;
        Self::require_point_owner(cache, from_point)?;
        Self::require_point_owner(cache, to_point)?;
        input::drag(cache.pid, from_point, to_point)
    }

    async fn describe_target(&self, generation: u64, target: &ActTarget) -> Option<String> {
        let cache_guard = self.cached(generation).ok()?;
        let cache = cache_guard.as_ref()?;
        match target {
            ActTarget::Coords { x, y } => Some(format!("coords=({x},{y})")),
            ActTarget::Element(r) => cache
                .elements
                .get(*r as usize - 1)
                .map(|e| format!("role={} label=\"{}\"", e.role, e.label)),
        }
    }

    async fn frontmost_app_name(&self) -> Option<String> {
        ax::frontmost_app().map(|(name, _)| name)
    }
}

#[cfg(test)]
mod tests {
    use super::MacosBackend;

    #[test]
    fn action_target_pid_verification_fails_closed() {
        assert!(MacosBackend::require_matching_pid(42, Some(42), "target").is_ok());
        assert!(MacosBackend::require_matching_pid(42, Some(7), "target").is_err());
        assert!(MacosBackend::require_matching_pid(42, None, "target").is_err());
    }
}
