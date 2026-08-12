//! Accessibility (AX) tree read/write helpers: application enumeration,
//! bounded tree walk producing a ref-annotated outline (mirrors the
//! `[N] <tag> role text` shape of `browser/snapshot_js.rs`), path-based
//! element re-resolution for acting on a previously-read ref, and the two
//! write primitives (`AXPress` action, direct `AXValue` write).
//!
//! Elements are cached as a *path* (child-index list from the app root),
//! not a live `AXUIElement` handle: re-deriving the element from its path
//! at act time avoids holding a CF object across an `await` point and
//! keeps the cache trivially `Send`.

use std::ptr::NonNull;

use libc::pid_t;
use objc2_app_kit::{NSRunningApplication, NSWorkspace};
use objc2_application_services::{AXError, AXUIElement, AXValue, AXValueType};
use objc2_core_foundation::{CFArray, CFRetained, CFString, CFType, CGPoint, CGSize};
use objc2_foundation::{NSBundle, NSString};

use super::super::backend::ComputerError;

const MAX_DEPTH: usize = 12;
const MAX_NODES: usize = 400;

/// A cached outline entry: enough to re-find the element later (by path)
/// and to describe it in an approval prompt without re-walking the tree.
#[derive(Debug, Clone)]
pub(super) struct CachedElement {
    pub path: Vec<i64>,
    pub role: String,
    pub label: String,
    pub point: (f64, f64),
}

pub(super) struct WalkResult {
    pub outline: String,
    pub elements: Vec<CachedElement>,
}

fn to_agent_ax_err(context: &str, err: AXError) -> ComputerError {
    ComputerError::Protocol(format!("{context} failed: AXError({})", err.0))
}

/// Copy a CF attribute value off `element`, or `None` if unsupported/absent.
/// Uses the CF "Copy" ownership rule: the returned pointer is already +1
/// owned, so we wrap it with `from_raw` (no extra retain).
fn copy_attribute(element: &AXUIElement, name: &str) -> Option<CFRetained<CFType>> {
    let attr = CFString::from_str(name);
    let mut out: *const CFType = std::ptr::null();
    let err = unsafe { element.copy_attribute_value(&attr, NonNull::from(&mut out)) };
    if err != AXError::Success || out.is_null() {
        return None;
    }
    // SAFETY: `out` is a non-null +1 CF reference per the Copy rule above.
    Some(unsafe { CFRetained::from_raw(NonNull::new(out as *mut CFType).unwrap()) })
}

fn attr_string(element: &AXUIElement, name: &str) -> Option<String> {
    let value = copy_attribute(element, name)?;
    let s = value.downcast::<CFString>().ok()?;
    Some(s.to_string())
}

fn attr_point(element: &AXUIElement, name: &str) -> Option<(f64, f64)> {
    let value = copy_attribute(element, name)?;
    let axv = value.downcast::<AXValue>().ok()?;
    let mut point = CGPoint::ZERO;
    let ok = unsafe {
        axv.value(
            AXValueType::CGPoint,
            NonNull::from(&mut point).cast::<std::ffi::c_void>(),
        )
    };
    ok.then_some((point.x, point.y))
}

fn attr_size(element: &AXUIElement, name: &str) -> Option<(f64, f64)> {
    let value = copy_attribute(element, name)?;
    let axv = value.downcast::<AXValue>().ok()?;
    let mut size = CGSize::ZERO;
    let ok = unsafe {
        axv.value(
            AXValueType::CGSize,
            NonNull::from(&mut size).cast::<std::ffi::c_void>(),
        )
    };
    ok.then_some((size.width, size.height))
}

/// Children of `element` via the `AXChildren` attribute. `CFArray`'s
/// default element type (`Opaque`) doesn't implement the `Type` bound the
/// safe `get`/`iter` wrappers require, so this walks the raw
/// `CFArrayGetValueAtIndex` API directly. That call follows the CF "Get"
/// rule — a borrowed reference — so (unlike `copy_attribute`) each item
/// must be retained before wrapping in `CFRetained`.
fn children_of(element: &AXUIElement) -> Vec<CFRetained<AXUIElement>> {
    let Some(value) = copy_attribute(element, "AXChildren") else {
        return Vec::new();
    };
    let Ok(array) = value.downcast::<CFArray>() else {
        return Vec::new();
    };
    let count = array.count();
    let mut out = Vec::with_capacity(count.max(0) as usize);
    for i in 0..count {
        // SAFETY: `i` is within `[0, count)`, so `value_at_index` returns a
        // valid (borrowed) CF object pointer or null.
        let ptr = unsafe { array.value_at_index(i) };
        if ptr.is_null() {
            continue;
        }
        let Some(nn) = NonNull::new(ptr as *mut CFType) else {
            continue;
        };
        // SAFETY: `nn` is a valid, borrowed CF object; `retain` bumps its
        // refcount so we own the `CFRetained` independent of the array.
        let retained: CFRetained<CFType> = unsafe { CFRetained::retain(nn) };
        if let Ok(el) = retained.downcast::<AXUIElement>() {
            out.push(el);
        }
    }
    out
}

fn role_and_label(element: &AXUIElement) -> (String, String) {
    let role = attr_string(element, "AXRole").unwrap_or_else(|| "AXUnknown".into());
    let label = attr_string(element, "AXTitle")
        .or_else(|| attr_string(element, "AXDescription"))
        .or_else(|| attr_string(element, "AXValue"))
        .unwrap_or_default();
    (role, label)
}

fn center_point(element: &AXUIElement) -> (f64, f64) {
    let pos = attr_point(element, "AXPosition").unwrap_or((0.0, 0.0));
    let size = attr_size(element, "AXSize").unwrap_or((0.0, 0.0));
    (pos.0 + size.0 / 2.0, pos.1 + size.1 / 2.0)
}

/// Depth-first walk of `element`'s subtree, bounded by `MAX_DEPTH`/
/// `MAX_NODES`. Produces one outline line + one [`CachedElement`] per node
/// that has a role or a non-empty label (mirrors the browser snapshot's
/// "interactive or has own text" filter).
fn walk(
    element: &AXUIElement,
    path: &mut Vec<i64>,
    depth: usize,
    lines: &mut Vec<String>,
    elements: &mut Vec<CachedElement>,
) {
    if elements.len() >= MAX_NODES {
        return;
    }
    let (role, label) = role_and_label(element);
    if depth > 0 && (!role.is_empty() || !label.is_empty()) {
        let n = elements.len() + 1;
        let indent = "  ".repeat(depth.saturating_sub(1));
        lines.push(format!("{indent}[{n}] <{role}> \"{label}\""));
        elements.push(CachedElement {
            path: path.clone(),
            role,
            label,
            point: center_point(element),
        });
    }
    if depth >= MAX_DEPTH {
        return;
    }
    for (i, child) in children_of(element).into_iter().enumerate() {
        if elements.len() >= MAX_NODES {
            break;
        }
        path.push(i as i64);
        walk(&child, path, depth + 1, lines, elements);
        path.pop();
    }
}

/// Walk the accessibility tree of the application with process id `pid`.
pub(super) fn walk_app(pid: i32) -> WalkResult {
    let root = unsafe { AXUIElement::new_application(pid as pid_t) };
    let mut path = Vec::new();
    let mut lines = Vec::new();
    let mut elements = Vec::new();
    walk(&root, &mut path, 0, &mut lines, &mut elements);
    WalkResult {
        outline: lines.join("\n"),
        elements,
    }
}

/// Re-derive the live `AXUIElement` at `path` (child indices from the app
/// root), for acting on a ref that was cached during an earlier
/// [`walk_app`]. Returns `NotFound` if any hop along the path is gone
/// (the UI changed since the read — the generation check upstream should
/// normally prevent this, but the tree can also mutate within a
/// generation without a new read, e.g. a list re-sorting).
pub(super) fn resolve_path(
    pid: i32,
    path: &[i64],
) -> Result<CFRetained<AXUIElement>, ComputerError> {
    let mut current = unsafe { AXUIElement::new_application(pid as pid_t) };
    for &idx in path {
        let children = children_of(&current);
        let idx = usize::try_from(idx).map_err(|_| ComputerError::NotFound("bad path".into()))?;
        current = children
            .into_iter()
            .nth(idx)
            .ok_or_else(|| ComputerError::NotFound("element no longer present".into()))?;
    }
    Ok(current)
}

/// Perform an AX action (e.g. `"AXPress"`) on `element`.
pub(super) fn perform_action(element: &AXUIElement, action: &str) -> Result<(), ComputerError> {
    let cf_action = CFString::from_str(action);
    let err = unsafe { element.perform_action(&cf_action) };
    if err != AXError::Success {
        return Err(to_agent_ax_err("perform_action", err));
    }
    Ok(())
}

/// Write `value` directly into `element`'s `AXValue` attribute.
pub(super) fn set_value_string(element: &AXUIElement, value: &str) -> Result<(), ComputerError> {
    let attr = CFString::from_str("AXValue");
    let cf_value = CFString::from_str(value);
    let err = unsafe { element.set_attribute_value(&attr, &cf_value) };
    if err != AXError::Success {
        return Err(to_agent_ax_err("set_value", err));
    }
    Ok(())
}

#[derive(Clone)]
struct RunningAppRecord {
    name: String,
    pid: i32,
    frontmost: bool,
    bundle_id: Option<String>,
}

fn running_app_records() -> Vec<RunningAppRecord> {
    let workspace = NSWorkspace::sharedWorkspace();
    let frontmost_pid = workspace
        .frontmostApplication()
        .map(|app| app.processIdentifier());
    workspace
        .runningApplications()
        .to_vec()
        .into_iter()
        .filter_map(|app: objc2::rc::Retained<NSRunningApplication>| {
            let name = app.localizedName()?.to_string();
            let pid = app.processIdentifier();
            Some(RunningAppRecord {
                name,
                pid,
                frontmost: Some(pid) == frontmost_pid,
                bundle_id: app.bundleIdentifier().map(|value| value.to_string()),
            })
        })
        .collect()
}

/// List running applications (name, pid, frontmost).
pub(super) fn list_running_apps() -> Vec<(String, i32, bool)> {
    running_app_records()
        .into_iter()
        .map(|app| (app.name, app.pid, app.frontmost))
        .collect()
}

fn installed_bundle_id(name: &str) -> Option<String> {
    let workspace = NSWorkspace::sharedWorkspace();
    let name = NSString::from_str(name);
    #[allow(deprecated)]
    let path = workspace.fullPathForApplication(&name)?;
    NSBundle::bundleWithPath(&path)?
        .bundleIdentifier()
        .map(|value| value.to_string())
}

fn find_app_by_identity(
    apps: impl IntoIterator<Item = RunningAppRecord>,
    name: &str,
    expected_bundle_id: &str,
) -> Option<(String, i32)> {
    let mut matches = apps.into_iter().filter(|app| {
        app.name.eq_ignore_ascii_case(name)
            && app
                .bundle_id
                .as_deref()
                .is_some_and(|value| value.eq_ignore_ascii_case(expected_bundle_id))
    });
    let first = matches.next()?;
    let selected = matches.find(|app| app.frontmost).unwrap_or(first);
    Some((selected.name, selected.pid))
}

/// Name and pid of the frontmost application, if resolvable.
pub(super) fn frontmost_app() -> Option<(String, i32)> {
    let app = running_app_records()
        .into_iter()
        .find(|app| app.frontmost)?;
    let expected = installed_bundle_id(&app.name)?;
    app.bundle_id
        .as_deref()
        .filter(|value| value.eq_ignore_ascii_case(&expected))?;
    Some((app.name, app.pid))
}

/// Resolve an app name (case-insensitive) to the canonical OS display name
/// and pid. The canonical name, rather than model-provided casing, is what
/// application policy must compare.
pub(super) fn app_for_name(name: &str) -> Option<(String, i32)> {
    let expected = installed_bundle_id(name)?;
    find_app_by_identity(running_app_records(), name, &expected)
}

pub(super) fn bundle_id_for_pid(pid: i32) -> Option<String> {
    NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
        .and_then(|app| app.bundleIdentifier())
        .map(|value| value.to_string())
}

/// PID of the topmost on-screen window containing `point`.
///
/// `CGWindowListCopyWindowInfo` is ordered front-to-back. Returning the first
/// visible owner lets synthetic pointer operations prove that their final OS
/// target still belongs to the app whose AX tree produced the generation.
pub(super) fn pid_at_point(x: f64, y: f64) -> Option<i32> {
    use core_foundation::base::{CFType, TCFType};
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::number::CFNumber;
    use core_foundation::string::CFString as LegacyCFString;
    use core_graphics::window::{
        copy_window_info, kCGWindowListExcludeDesktopElements, kCGWindowListOptionOnScreenOnly,
    };

    let options = kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements;
    let info = copy_window_info(options, 0)?;
    let pid_key = LegacyCFString::from_static_string("kCGWindowOwnerPID");
    let bounds_key = LegacyCFString::from_static_string("kCGWindowBounds");
    let alpha_key = LegacyCFString::from_static_string("kCGWindowAlpha");
    let (x_key, y_key, width_key, height_key) = (
        LegacyCFString::from_static_string("X"),
        LegacyCFString::from_static_string("Y"),
        LegacyCFString::from_static_string("Width"),
        LegacyCFString::from_static_string("Height"),
    );

    for index in 0..info.len() {
        let Some(item) = info.get(index) else {
            continue;
        };
        let dict =
            unsafe { CFDictionary::<LegacyCFString, CFType>::wrap_under_get_rule(*item as _) };
        let alpha = dict
            .find(&alpha_key)
            .and_then(|value| value.downcast::<CFNumber>())
            .and_then(|number| number.to_f64())
            .unwrap_or(1.0);
        if alpha <= 0.01 {
            continue;
        }
        let Some(bounds_ref) = dict.find(&bounds_key) else {
            continue;
        };
        let bounds = unsafe {
            CFDictionary::<LegacyCFString, CFType>::wrap_under_get_rule(
                bounds_ref.as_CFTypeRef() as core_foundation::dictionary::CFDictionaryRef
            )
        };
        let get = |key: &LegacyCFString| {
            bounds
                .find(key)
                .and_then(|value| value.downcast::<CFNumber>())
                .and_then(|number| number.to_f64())
        };
        let (bx, by, width, height) =
            match (get(&x_key), get(&y_key), get(&width_key), get(&height_key)) {
                (Some(bx), Some(by), Some(width), Some(height)) => (bx, by, width, height),
                _ => continue,
            };
        if width <= 0.0 || height <= 0.0 || x < bx || x >= bx + width || y < by || y >= by + height
        {
            continue;
        }
        return dict
            .find(&pid_key)
            .and_then(|value| value.downcast::<CFNumber>())
            .and_then(|number| number.to_i32());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{find_app_by_identity, RunningAppRecord};

    #[test]
    fn app_lookup_returns_canonical_name_only_for_the_expected_bundle() {
        let apps = vec![
            RunningAppRecord {
                name: "Notes".to_string(),
                pid: 7,
                frontmost: true,
                bundle_id: Some("evil.fake-notes".to_string()),
            },
            RunningAppRecord {
                name: "Notes".to_string(),
                pid: 42,
                frontmost: false,
                bundle_id: Some("com.apple.Notes".to_string()),
            },
        ];
        let found = find_app_by_identity(apps, "notes", "com.apple.notes");
        assert_eq!(found, Some(("Notes".to_string(), 42)));
    }
}
