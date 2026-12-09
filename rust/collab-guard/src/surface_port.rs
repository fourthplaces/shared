//! Medium-agnostic 6-message container port (`SurfacePort`) between a host canvas (Mothership
//! desktop, Web, or native iOS/iPadOS SwiftUI) and an embedded collaborative app (Dotwork,
//! multiplayer code editors, research boards, etc.).
//!
//! Pure data contract (`v = 1`) with zero DOM, iframe, or app-specific dependencies:
//! - App → Host: `capabilities`, `engagement`, `activity`, `following`
//! - Host → App: `follow`, `focus`

use serde::{Deserialize, Serialize};

/// Current protocol version for [`SurfaceAppMessage`] and [`SurfaceHostMessage`].
pub const SURFACE_PORT_VERSION: u8 = 1;

/// Collaborative capability declared by an embedded surface.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceCoeditCapability {
    /// Independent local viewport (e.g. plain localhost dev server or third-party cloud WebView).
    /// Each viewer interacts freely with their own DOM; no baton lock and no identity headers.
    #[default]
    Independent,
    /// Shared single framebuffer/OS mouse (Remote Desktop, WebRTC native app, Cua sandbox, Live SwiftUI runner).
    /// One participant holds the `ControlBaton` at a time while others watch and laser-point.
    SingleDriver,
    /// Multiple participants hold independent viewports, synced state, live cursors, and personal undo stacks.
    Shared,
}

/// Messages sent from an embedded app to its host container (`App -> Host`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SurfaceAppMessage {
    /// Advertises whether this surface supports independent multiplayer co-editing, follow, and focus.
    #[serde(rename_all = "camelCase")]
    Capabilities {
        v: u8,
        coedit: SurfaceCoeditCapability,
        #[serde(default)]
        supports_follow: bool,
        #[serde(default)]
        supports_focus: bool,
    },
    /// Signals active user engagement inside the surface (pointer focus/tap/edit — never passive hover).
    /// Hosts use this to hand off the outer board cursor into a card-header badge with zero double cursor.
    #[serde(rename_all = "camelCase")]
    Engagement {
        v: u8,
        engaged: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        surface_id: Option<String>,
    },
    /// Short live status cue for the card header (e.g. `"HeroCard.pc"`), optional selection context
    /// for host chat/agents, and optional live-mode driver cue for shared native previews.
    #[serde(rename_all = "camelCase")]
    Activity {
        v: u8,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        interactive_driver: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selection_data: Option<serde_json::Value>,
    },
    /// Reports whether the local user is currently following a teammate inside the surface
    /// (`None` when Follow Mode breaks free on pan/zoom or manual stop).
    #[serde(rename_all = "camelCase")]
    Following {
        v: u8,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_principal_id: Option<String>,
    },
}

/// Messages sent from a host container into an embedded app (`Host → App`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SurfaceHostMessage {
    /// Engages Follow Mode on `target_principal_id` (or stops following when `None`).
    #[serde(rename_all = "camelCase")]
    Follow {
        v: u8,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_principal_id: Option<String>,
    },
    /// Gently glides the viewport to `target_id` strictly for `for_principal_id` (never yanking teammates).
    #[serde(rename_all = "camelCase")]
    Focus {
        v: u8,
        target_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        for_principal_id: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surface_port_messages_roundtrip_with_canonical_wire_shape() {
        let app_msgs = vec![
            SurfaceAppMessage::Capabilities {
                v: SURFACE_PORT_VERSION,
                coedit: SurfaceCoeditCapability::Shared,
                supports_follow: true,
                supports_focus: true,
            },
            SurfaceAppMessage::Engagement {
                v: SURFACE_PORT_VERSION,
                engaged: true,
                surface_id: Some("surf_1".into()),
            },
            SurfaceAppMessage::Activity {
                v: SURFACE_PORT_VERSION,
                summary: Some("HeroCard.pc".into()),
                target_id: Some("node-hero".into()),
                interactive_driver: None,
                selection_data: Some(serde_json::json!({ "nodeId": "node-hero" })),
            },
            SurfaceAppMessage::Following {
                v: SURFACE_PORT_VERSION,
                target_principal_id: Some("grant:g_alex".into()),
            },
        ];
        for msg in app_msgs {
            let Ok(raw) = serde_json::to_string(&msg) else {
                panic!("serialize app message");
            };
            let Ok(parsed) = serde_json::from_str::<SurfaceAppMessage>(&raw) else {
                panic!("deserialize app message: {raw}");
            };
            assert_eq!(parsed, msg);
        }

        let host_msgs = vec![
            SurfaceHostMessage::Follow {
                v: SURFACE_PORT_VERSION,
                target_principal_id: Some("grant:g_alex".into()),
            },
            SurfaceHostMessage::Focus {
                v: SURFACE_PORT_VERSION,
                target_id: "HeroCard.pc#cta".into(),
                for_principal_id: Some("local".into()),
            },
        ];
        for msg in host_msgs {
            let Ok(raw) = serde_json::to_string(&msg) else {
                panic!("serialize host message");
            };
            let Ok(parsed) = serde_json::from_str::<SurfaceHostMessage>(&raw) else {
                panic!("deserialize host message: {raw}");
            };
            assert_eq!(parsed, msg);
        }
    }
}
