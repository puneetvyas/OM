//! Detached panel windows: labels, popout URLs, and open/close commands.

use crate::windows::attach_desktop_window_destroy_hook;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder};

static WINDOW_SEQ: AtomicU64 = AtomicU64::new(1);

/// Tracks programmatic window closes so `WindowEvent::Destroyed` does not emit `om://panel-reattach` (`X1-11`).
#[derive(Default)]
pub struct ExpectedCloses(Mutex<HashSet<String>>);

impl ExpectedCloses {
    pub fn mark(&self, label: &str) {
        if let Ok(mut guard) = self.0.lock() {
            guard.insert(label.to_string());
        }
    }

    pub fn take(&self, label: &str) -> bool {
        self.0
            .lock()
            .map(|mut guard| guard.remove(label))
            .unwrap_or(false)
    }
}

/// RFC 3986 percent-encoding for query parameter values so symbols like `M&M`, `J&KBANK`, or
/// index names containing spaces (`NIFTY 50`) round-trip without truncation (`C2-3`, `X1-11`).
pub fn encode_query_component(raw: &str) -> Result<String, String> {
    if raw.chars().any(|c| c.is_control()) {
        return Err("query parameter must not contain control characters".into());
    }
    let mut out = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        let is_unreserved =
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if is_unreserved {
            out.push(*byte as char);
        } else {
            out.push('%');
            out.push_str(&format!("{byte:02X}"));
        }
    }
    Ok(out)
}

/// Builds a popout URL with percent-encoded panel, link group, exchange, symbol, layout ID, and slot ID.
pub fn build_popout_url(
    panel_id: &str,
    link_group: &str,
    exchange: Option<&str>,
    symbol: Option<&str>,
    layout_id: Option<&str>,
    slot_id: Option<&str>,
) -> Result<String, String> {
    let mut url = format!(
        "index.html?popout={}&link={}",
        encode_query_component(panel_id)?,
        encode_query_component(link_group)?
    );
    if let (Some(ex), Some(sym)) = (exchange, symbol) {
        if !ex.trim().is_empty() && !sym.trim().is_empty() {
            url.push_str(&format!(
                "&ex={}&sym={}",
                encode_query_component(ex.trim())?,
                encode_query_component(sym.trim())?
            ));
        }
    }
    if let Some(lid) = layout_id {
        if !lid.trim().is_empty() {
            url.push_str(&format!("&layout={}", encode_query_component(lid.trim())?));
        }
    }
    if let Some(sid) = slot_id {
        if !sid.trim().is_empty() {
            url.push_str(&format!("&slot={}", encode_query_component(sid.trim())?));
        }
    }
    Ok(url)
}

pub(crate) fn sanitize_label_part(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect()
}

/// Computes a deterministic window label scoped by `(layout_id, slot_id)` so two layouts
/// sharing a slot ID never collide, and standalone order tickets reuse one window (`X1-11`, `X1-14`).
pub fn resolve_panel_window_label(
    panel_id: &str,
    layout_id: Option<&str>,
    slot_id: Option<&str>,
    seq: u64,
) -> Result<String, String> {
    if let Some(s) = slot_id {
        let safe_slot = sanitize_label_part(s);
        if safe_slot.is_empty() {
            return Err("invalid slot_id".into());
        }
        if let Some(lid) = layout_id {
            let safe_layout = sanitize_label_part(lid);
            if safe_layout.is_empty() {
                return Err("invalid layout_id".into());
            }
            return Ok(format!("panel-l-{safe_layout}-s-{safe_slot}"));
        }
        return Ok(format!("panel-slot-{safe_slot}"));
    }
    let safe_label_part = sanitize_label_part(panel_id);
    if safe_label_part.is_empty() {
        return Err("invalid panel_id".into());
    }
    if panel_id == "order_ticket" {
        return Ok("panel-order_ticket".to_string());
    }
    Ok(format!("panel-{safe_label_part}-{seq}"))
}

/// Opens a secondary multi-monitor window for any panel (`WSP-1`), forwarding its encoded symbol
/// and optionally restoring/tracking layout-scoped detached slot bounds (`X1-11`, `X1-14`).
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn open_panel_window(
    app: AppHandle,
    panel_id: String,
    title: String,
    link_group: String,
    exchange: Option<String>,
    symbol: Option<String>,
    layout_id: Option<String>,
    slot_id: Option<String>,
    x: Option<f64>,
    y: Option<f64>,
    width: Option<f64>,
    height: Option<f64>,
) -> Result<String, String> {
    let seq = WINDOW_SEQ.fetch_add(1, Ordering::Relaxed);
    let label =
        resolve_panel_window_label(&panel_id, layout_id.as_deref(), slot_id.as_deref(), seq)?;
    let url = build_popout_url(
        &panel_id,
        &link_group,
        exchange.as_deref(),
        symbol.as_deref(),
        layout_id.as_deref(),
        slot_id.as_deref(),
    )?;

    if let Some(existing) = app.get_webview_window(&label) {
        if let (Some(w), Some(h)) = (width, height) {
            if w.is_finite() && h.is_finite() {
                let _ = existing.set_size(tauri::LogicalSize::new(w.max(420.0), h.max(320.0)));
            }
        }
        if let (Some(px), Some(py)) = (x, y) {
            if px.is_finite() && py.is_finite() {
                let _ = existing.set_position(tauri::LogicalPosition::new(px, py));
            }
        }
        let _ = existing.set_focus();
        return Ok(label);
    }

    let mut builder = WebviewWindowBuilder::new(&app, &label, WebviewUrl::App(url.into()))
        .title(title)
        .inner_size(
            width.unwrap_or(760.0).max(420.0),
            height.unwrap_or(580.0).max(320.0),
        )
        .min_inner_size(420.0, 320.0);
    if let (Some(px), Some(py)) = (x, y) {
        if px.is_finite() && py.is_finite() {
            builder = builder.position(px, py);
        }
    }
    let window = builder
        .build()
        .map_err(|e| format!("failed to open popout window: {e}"))?;
    attach_desktop_window_destroy_hook(&window);

    if let Some(sid) = slot_id {
        let app_handle = app.clone();
        let win_handle = window.clone();
        let lid = layout_id;
        let label_clone = label.clone();
        window.on_window_event(move |event| match event {
            tauri::WindowEvent::Moved(_) | tauri::WindowEvent::Resized(_) => {
                let scale = win_handle.scale_factor().unwrap_or(1.0).max(0.5);
                if let (Ok(pos), Ok(size)) = (win_handle.outer_position(), win_handle.inner_size())
                {
                    let _ = app_handle.emit(
                        "om://panel-bounds",
                        serde_json::json!({
                            "layoutId": lid,
                            "slotId": sid,
                            "x": (pos.x as f64) / scale,
                            "y": (pos.y as f64) / scale,
                            "width": (size.width as f64) / scale,
                            "height": (size.height as f64) / scale,
                        }),
                    );
                }
            }
            tauri::WindowEvent::Destroyed => {
                // Skip reattach emit on programmatic closes (e.g., layout switches) (`X1-11`).
                if app_handle.state::<ExpectedCloses>().take(&label_clone) {
                    return;
                }
                let _ = app_handle.emit(
                    "om://panel-reattach",
                    serde_json::json!({ "layoutId": lid, "slotId": sid }),
                );
            }
            _ => {}
        });
    }
    Ok(label)
}

/// Closes a detached panel popout window by `(layout_id, slot_id)` when re-attaching or switching layouts (`X1-11`).
#[tauri::command]
pub(crate) async fn close_panel_window(
    app: AppHandle,
    slot_id: String,
    layout_id: Option<String>,
) -> Result<(), String> {
    let label = resolve_panel_window_label("watchlist", layout_id.as_deref(), Some(&slot_id), 0)?;
    if let Some(window) = app.get_webview_window(&label) {
        app.state::<ExpectedCloses>().mark(&label);
        let _ = window.close();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn popout_url_percent_encodes_ampersand_and_space_symbols_without_truncation() {
        let mm =
            build_popout_url("order_ticket", "A", Some("NSE"), Some("M&M"), None, None).unwrap();
        assert_eq!(mm, "index.html?popout=order_ticket&link=A&ex=NSE&sym=M%26M");

        let nifty = build_popout_url(
            "depth",
            "B",
            Some("NSE"),
            Some("NIFTY 50"),
            Some("custom-1"),
            Some("p-depth"),
        )
        .unwrap();
        assert_eq!(
            nifty,
            "index.html?popout=depth&link=B&ex=NSE&sym=NIFTY%2050&layout=custom-1&slot=p-depth"
        );

        assert!(build_popout_url("depth", "A", Some("NSE"), Some("BAD\nSYM"), None, None).is_err());
    }

    #[test]
    fn panel_window_labels_are_deterministic_for_slots_and_order_ticket() {
        assert_eq!(
            resolve_panel_window_label("watchlist", Some("custom-1"), Some("p-wl"), 7).unwrap(),
            "panel-l-custom-1-s-p-wl"
        );
        assert_ne!(
            resolve_panel_window_label("watchlist", Some("custom-1"), Some("p-wl"), 7).unwrap(),
            resolve_panel_window_label("watchlist", Some("custom-2"), Some("p-wl"), 7).unwrap()
        );
        assert_eq!(
            resolve_panel_window_label("watchlist", None, Some("p-wl"), 7).unwrap(),
            "panel-slot-p-wl"
        );
        assert_eq!(
            resolve_panel_window_label("order_ticket", None, None, 9).unwrap(),
            "panel-order_ticket"
        );
        assert_eq!(
            resolve_panel_window_label("depth", None, None, 12).unwrap(),
            "panel-depth-12"
        );
        assert!(resolve_panel_window_label("watchlist", None, Some("!!!"), 1).is_err());
    }

    #[test]
    fn expected_closes_suppresses_programmatic_close_only_once() {
        let closes = ExpectedCloses::default();
        assert!(!closes.take("panel-l-intraday-s-p-depth"));
        closes.mark("panel-l-intraday-s-p-depth");
        assert!(closes.take("panel-l-intraday-s-p-depth"));
        assert!(!closes.take("panel-l-intraday-s-p-depth"));
    }
}
