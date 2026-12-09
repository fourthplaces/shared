# collab-guard

Domain-free security, identity, federated proxy signing, hierarchical leasing, presence/laser-ping, single-driver control baton, and container-port wire primitives for local-first multiplayer hubs.

Pairs with [`@fourthplaces/surface-port`](../../ts/surface-port/README.md) (TypeScript) and [`SurfacePort.swift`](../../swift/README.md) (Swift).

## The problem

Every local-first collaborative daemon (Mothership, Dotwork, or any embedded surface hub) has to solve the same subtle concurrency and security problems:

- **Localhost exposure & remote auth drift:** Leaving remote mode enabled without a bearer token, falling victim to DNS rebinding (`Host` spoofing) or cross-origin WebSocket hijacking (`Origin`), or leaking tokens via query parameters.
- **Forged identity & sticky revoked sessions:** Allowing route handlers to construct arbitrary principals, or revoking a guest invite while their delegated agents keep reading or reusing live-view cursors.
- **Unauthenticated reverse-proxied child apps:** Forwarding identity headers to embedded child apps without constant-time HMAC verification, replay bounds, or per-surface key isolation.
- **Racy field edits & stuck locks:** Letting two collaborators or tabs overwrite the same node/field, or locking the entire root `/` path with no fencing tokens or host override.
- **Multi-device presence & single-driver chaos:** Letting one user hijack another's presence session, losing an agent's paused state when a human steps in to click a browser surface, or forgetting to release held keys/pointers on control transfer.

`collab-guard` provides pure, deterministic, zero-I/O state machines and fail-closed security primitives for all of these:

- **Pure synchronous core by default:** Zero `tokio` under default features (WASM and pure domain cores can depend on it directly). All time-based state machines accept caller-supplied monotonic `u64` milliseconds—immune to wall-clock jumps across laptop sleep.
- **Type-enforced localhost/remote guard:** `GuardMode::RemoteEnabled { bearer: NonEmptySecret }` makes remote mode without a bearer token unrepresentable. Strictly header-only bearer extraction (`Authorization: Bearer ...`).
- **Fail-closed secrets & CSPRNG:** `NonEmptySecret` rejects blank values, redacts `Debug`, and compares via `constant_time_eq`. `random_hex_token` uses OS CSPRNG (`getrandom`) and fails closed on entropy error.
- **Proof-token identity + instant cascade revocation (`revocation` feature):** Private fields on `VerifiedGrant<R>` and `Principal<R>` prevent forgery outside the auth boundary. `Principal::delegate` shares the parent's `RevocationSignal` and roots `on_behalf_of_grant` to the root grant, so one `RevocationSwitch::revoke()` immediately revokes humans, children, and grandchildren.
- **Fail-closed HMAC proxy identity (`X-Fourthplaces-Principal`):** Pure RFC 2104 HMAC-SHA256 (`v1.<b64url(json)>.<hex-mac>`) verified in constant time *before* base64 decoding or JSON parsing, with per-target subkey derivation (`derive_scoped_proxy_secret`), replay/skew bounds, `surface_id` binding, and Omono-aligned `PrincipalKind` invariants.
- **Hierarchical token-fenced `LeaseTable`:** Rejects empty/root paths, detects ancestor/descendant prefix conflicts, assigns monotonic `u64` fencing tokens, enforces per-principal caps, and supports owner `steal` / override.
- **Multi-device `PresenceSwitchboard<P>` & `SurfacePing`:** Session-ownership checks block cross-principal hijack; deterministic FNV-1a palette assignment across the canonical 8-color `DEFAULT_PARTICIPANT_PALETTE`; smooth `Active → Away → Expired` sweep transitions; bounded normalized `(0..=1, 0..=1)` laser pings.
- **Atomic `ControlBaton`:** Seamless same-principal multi-device handoff, human takeover saving `paused_agent` for one-click `handback`, `cancel_previous_session_id` for synthetic `pointerUp`/`keyUp` release, cascading `revoke_principal` for `PersonalAgent`s (while preserving room-owned `ServiceAgent`s), and idle auto-release for humans (never agents).
- **Medium-agnostic `SurfacePort` v1 wire types:** 6-message `SurfaceAppMessage` (4) / `SurfaceHostMessage` (2) matching TS and Swift wire-for-wire.

## How to use it

### Installation & features

```toml
[dependencies]
# Pure synchronous core (no tokio):
collab-guard = { git = "https://github.com/fourthplaces/shared.git", rev = "<sha>" }

# With async cascade revocation (VerifiedGrant, Principal, RevocationSwitch):
collab-guard = { git = "https://github.com/fourthplaces/shared.git", rev = "<sha>", features = ["revocation"] }
```

All public items are re-exported flat at the crate root `collab_guard::*`.

### Subsystems at a glance

| Subsystem | Key types & functions | Feature |
|---|---|---|
| Secrets | `NonEmptySecret`, `SecretError`, `constant_time_eq`, `sha256_hex`, `random_hex_token` | default |
| HTTP/WS Guard | `LocalhostGuard`, `GuardMode`, `GuardError` | default |
| Proof Identity | `RevocationSwitch`, `RevocationSignal`, `VerifiedGrant<R>`, `Principal<R>`, `PrincipalBadge` | `revocation` |
| Proxy Identity | `ProxyPrincipal`, `PrincipalKind`, `ProxyRole`, `sign_proxy_identity`, `verify_proxy_identity`, `derive_scoped_proxy_secret`, `proxy_secret_from_env` | default |
| Leases | `FieldPath`, `FieldLease`, `LeaseTable`, `LeaseConflict`, `LeaseError` | default |
| Presence & Pings | `PresenceSwitchboard<P>`, `PresenceConfig`, `PresenceEntry<P>`, `PresenceStatus`, `SurfacePing`, `DEFAULT_PARTICIPANT_PALETTE`, `palette_color_for_slot` | default |
| Control Baton | `ControlBaton`, `BatonHolder`, `BatonSnapshot`, `BatonTransfer`, `NeedsHumanPrompt` | default |
| Surface Port v1 | `SURFACE_PORT_VERSION`, `SurfaceCoeditCapability`, `SurfaceAppMessage`, `SurfaceHostMessage` | default |

## Examples

### 1. Protecting HTTP and WebSocket routes with `LocalhostGuard`

```rust
use collab_guard::{LocalhostGuard, NonEmptySecret};

fn build_guard(token: &str) -> Result<LocalhostGuard, Box<dyn std::error::Error>> {
    let bearer = NonEmptySecret::new(token)?;
    Ok(LocalhostGuard::remote_enabled(bearer)
        .allow_host("studio.tailnet.ts.net")
        .allow_origin("https://studio.tailnet.ts.net"))
}

fn check_request(
    guard: &LocalhostGuard,
    host: Option<&str>,
    origin: Option<&str>,
    auth: Option<&str>,
) -> Result<(), collab_guard::GuardError> {
    guard.validate_host(host)?;
    guard.validate_origin(origin)?;
    guard.verify_bearer(auth)?;
    Ok(())
}
```

### 2. Per-surface HMAC proxy identity between host and embedded child app

`derive_scoped_proxy_secret` isolates each proxied child app so a compromised child cannot forge `X-Fourthplaces-Principal` headers for sibling apps:

```rust
use collab_guard::{
    derive_scoped_proxy_secret, proxy_secret_from_env, sign_proxy_identity, verify_proxy_identity,
    NonEmptySecret, ProxyPrincipal, DEFAULT_PROXY_IDENTITY_MAX_AGE_MS, PROXY_IDENTITY_HEADER,
};

fn host_stamp_header(master: &NonEmptySecret, now_ms: u64) -> Result<String, collab_guard::ProxyIdentityError> {
    let scoped = derive_scoped_proxy_secret(master, "port:8651");
    let principal = ProxyPrincipal::personal_agent(
        "agent:claude-1",
        "Claude",
        "grant:g_alex",
        "surf_canvas_1",
        now_ms,
    )
    .with_palette_slot(2);

    // Attach to proxied request under PROXY_IDENTITY_HEADER ("x-fourthplaces-principal"):
    let _header_name = PROXY_IDENTITY_HEADER;
    sign_proxy_identity(&scoped, &principal)
}

fn child_app_verify(header_value: &str, now_ms: u64) -> Option<ProxyPrincipal> {
    // Fail closed: when FOURTHPLACES_PROXY_SECRET is unset (standalone mode), ignore inbound headers.
    let secret = proxy_secret_from_env()?;
    verify_proxy_identity(
        &secret,
        header_value,
        Some("surf_canvas_1"),
        now_ms,
        DEFAULT_PROXY_IDENTITY_MAX_AGE_MS,
    )
    .ok()
}
```

### 3. Proof-token grants and instant cascade revocation (`revocation` feature)

```rust
use collab_guard::{Principal, RevocationSwitch};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Owner,
    Guest,
    Agent,
}

fn delegate_and_revoke() {
    let switch = RevocationSwitch::new();
    let grant = switch
        .mint_grant("grant-alex-1", "Alex", Role::Guest)
        .expect("switch is active");

    let alex = Principal::from_grant(&grant);
    let agent = Principal::delegate(&alex, "agent:node-7", Role::Agent, "@designer");

    // Bind live-view cursors to the exact grant so revoke + re-invite cannot reuse old cursors:
    assert_eq!(agent.cursor_reader(), "delegate:agent:node-7@grant-alex-1");
    assert!(!agent.is_revoked());

    // Single revocation immediately invalidates grant, alex, and all descendant delegates:
    switch.revoke();
    assert!(alex.is_revoked());
    assert!(agent.is_revoked());
}
```

### 4. Hierarchical, token-fenced field leases (`LeaseTable`)

```rust
use collab_guard::{FieldPath, LeaseError, LeaseTable};

fn edit_with_leases(now_mono_ms: u64) -> Result<(), LeaseError> {
    let mut table = LeaseTable::default(); // default cap: 64 active leases per principal
    let card_padding = FieldPath::parse_non_empty("pc/Card.pc/padding")?;
    let card_root = FieldPath::parse_non_empty("pc/Card.pc")?;

    let lease = table.acquire(&card_padding, "grant-alex", "Alex", 30_000, now_mono_ms)?;

    // Ancestor or descendant paths conflict with an active lease:
    assert!(matches!(
        table.acquire(&card_root, "grant-sam", "Sam", 30_000, now_mono_ms + 100),
        Err(LeaseError::Held(_))
    ));

    // Writes must present the matching monotonic fencing token:
    table.check_write(&card_padding, "grant-alex", Some(lease.lease_token), now_mono_ms + 500)?;

    // Owner escape hatch breaks a stuck lease and invalidates the previous token:
    let stolen = table.steal(&card_padding, "local", "Host", 30_000, now_mono_ms + 1_000)?;
    assert!(stolen.lease_token > lease.lease_token);
    Ok(())
}
```

### 5. Multi-device presence, palette slots, and laser pings (`PresenceSwitchboard`)

```rust
use collab_guard::{
    palette_color_for_slot, PresenceConfig, PresenceStatus, PresenceSwitchboard,
};

#[derive(Clone, Debug)]
struct CursorPayload {
    x: f32,
    y: f32,
}

fn track_presence() {
    let mut board = PresenceSwitchboard::<CursorPayload>::new(PresenceConfig::default());

    let entry = board
        .upsert("sess-mac", "local", "Craig", CursorPayload { x: 120.0, y: 80.0 }, 1_000)
        .unwrap();
    let _hex = palette_color_for_slot(entry.palette_slot);

    // Emit a bounded normalized (0..=1) laser ping on a surface:
    let ping = board.emit_ping(
        "surf_1",
        "sess-mac",
        "local",
        "Craig",
        0.42,
        0.65,
        Some("Check spacing here".into()),
        None,
        1_200,
    );
    assert_eq!(board.active_pings_for("surf_1", 1_500).len(), 1);
    assert_eq!(ping.palette_slot, entry.palette_slot);

    // After away_after_ms (8s), sweep smoothly marks idle sessions Away before expiring them:
    let diff = board.sweep(10_000);
    assert_eq!(diff.transitioned_to_away, vec!["sess-mac"]);
    assert_eq!(board.most_recent_session_for("local").unwrap().status, PresenceStatus::Away);
}
```

### 6. Single-driver `ControlBaton`: agent takeover, multi-device handoff, and handback

```rust
use collab_guard::{BatonHolder, ControlBaton, PrincipalKind, DEFAULT_BATON_IDLE_RELEASE_MS};

fn drive_surface() {
    let mut baton = ControlBaton::new(DEFAULT_BATON_IDLE_RELEASE_MS);

    let agent = BatonHolder {
        session_id: "s-agent".into(),
        principal_id: "agent:qa".into(),
        label: "Visual QA".into(),
        kind: PrincipalKind::PersonalAgent,
        on_behalf_of: Some("local".into()),
        palette_slot: Some(1),
        activity_label: Some("Testing checkout".into()),
        claimed_at_ms: 1_000,
        last_input_at_ms: 1_000,
    };
    baton.claim(agent, 1_000);
    baton.set_needs_human("s-agent", Some("local".into()), Some("2FA code needed".into()), 1_100);

    // Human steps in from Mac: saves paused_agent, clears needs_human, returns session to cancel:
    let mac = BatonHolder {
        session_id: "s-mac".into(),
        principal_id: "local".into(),
        label: "Craig".into(),
        kind: PrincipalKind::Human,
        on_behalf_of: None,
        palette_slot: Some(0),
        activity_label: None,
        claimed_at_ms: 2_000,
        last_input_at_ms: 2_000,
    };
    let t_takeover = baton.claim(mac, 2_000);
    assert_eq!(t_takeover.cancel_previous_session_id.as_deref(), Some("s-agent"));
    assert!(t_takeover.snapshot.paused_agent.is_some());
    assert!(t_takeover.snapshot.needs_human.is_none());

    // Same human taps from iPad: seamless self-handoff preserves paused_agent:
    let ipad = BatonHolder {
        session_id: "s-ipad".into(),
        principal_id: "local".into(),
        label: "Craig".into(),
        kind: PrincipalKind::Human,
        on_behalf_of: None,
        palette_slot: Some(0),
        activity_label: None,
        claimed_at_ms: 3_000,
        last_input_at_ms: 3_000,
    };
    let t_handoff = baton.claim(ipad, 3_000);
    assert!(t_handoff.seamless_self_handoff);

    // One-click handback resumes the paused agent:
    let t_back = baton.handback("s-ipad", 4_000).unwrap();
    assert_eq!(t_back.snapshot.holder.unwrap().session_id, "s-agent");
}
```

## What it does not do

- **No HTTP/WebSocket server, router, DOM, or transport I/O:** Bring your own `axum`, `tonic`, or IPC layer.
- **No persistence or document CRDTs:** Presence payloads `P`, storage, and document merges belong to the consuming app.
- **No internal wall-clock reads:** Pass monotonic `u64` milliseconds into `LeaseTable`, `PresenceSwitchboard`, and `ControlBaton`.
- **No URL query-parameter bearer tokens:** `LocalhostGuard::extract_bearer` only reads the `Authorization` header.

## Cross-language pairing

| Concept | Rust (`collab-guard`) | TypeScript ([`@fourthplaces/surface-port`](../../ts/surface-port/README.md)) | Swift ([`SurfacePort.swift`](../../swift/README.md)) |
|---|---|---|---|
| Protocol version | `SURFACE_PORT_VERSION` (`1`) | `SURFACE_PORT_VERSION` (`1`) | `SurfacePortConstants.version` (`1`) |
| 8-color palette | `DEFAULT_PARTICIPANT_PALETTE` | `DEFAULT_PARTICIPANT_PALETTE` | `SurfacePortConstants.participantPalette` |
| Shared DTOs | `PrincipalKind`, `BatonHolder`, `NeedsHumanPrompt`, `BatonSnapshot`, `SurfacePing` | Identical TS interfaces (`camelCase`) | Identical `Codable, Sendable` structs |
| 6-message port | `SurfaceAppMessage`, `SurfaceHostMessage` | Discriminated unions + strict validators + `./browser` `postMessage` adapter | `Codable` enums + `InProcessSurfacePort` |
