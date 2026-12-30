# review-gate

Pure, zero-I/O, zero-`tokio`, `#![forbid(unsafe_code)]` human-in-the-loop `ReviewGate` contract shared across Fourth Places hosts (Protozoa, Mothership, Airlock, Porter).

## Design (Clean-Room Occam's Razor)

Not a second state machine — lifecycle, tainting, quorum, and durability stay in the host (`honeycomb`, `airlock`, or host SQLite). `review-gate` owns strictly:

1. **4 pure read-only media primitives (`ReviewArtifact`):**
   - `Fields` — locked key/value summary rows (recipients, portal, amount, branch, SHA)
   - `Markdown` — prose, diffs, grade sheets, message bodies, smell reports
   - `Media` — photos, portal screenshots, PDFs, audio clips (safe URI schemes only)
   - `SandboxedHtml` — custom visual previews rendered strictly inside `<iframe sandbox="" srcdoc="...">`
2. **1 composable human input list (`inputs: Vec<InputField>`):**
   - `Text` | `TextArea` | `Select` | `MultiSelect` | `Bool`
   - `inputs: []` collapses automatically to a 1-tap `Confirm` (`SurfacePresentation::InlineConfirm`)
   - `inputs: [Select(<= 4 options)]` collapses to inline buttons (`SurfacePresentation::InlineSingleSelect`)
   - Any richer combination renders a crisp review page (`SurfacePresentation::WebReviewPage`)
3. **Cryptographic digest binding (`canonical_digest` + `validate_response`):**
   - Deterministic SHA-256 over canonical sorted-key JSON prevents bait-and-switch between proposal and approval.
   - Constant-time digest comparison, required-field enforcement, valid option ID checks, and `MultiSelect` bounds validation.
4. **Hardened zero-dependency HTML renderer (`render_gate_html`, `render_gates_inbox_html`):**
   - Strict HTML escaping on all untrusted fields.
   - `SandboxedHtml` isolated inside `<iframe sandbox="" referrerpolicy="no-referrer" srcdoc="...">` (zero scripts, zero same-origin, zero forms, zero top navigation).
   - Bearer token read from URL fragment `#token=...` (never query string) and immediately stripped via `history.replaceState`.
