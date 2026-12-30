use std::fmt::Write as _;

macro_rules! pushf {
    ($dst:expr, $($arg:tt)*) => {
        let _ = write!($dst, $($arg)*).ok();
    };
}

use crate::digest::canonical_digest;
use crate::types::{GateResponse, InputField, ReviewArtifact, ReviewGate};

/// Summary row for [`render_gates_inbox_html`].
#[derive(Debug, Clone)]
pub struct GateInboxRow {
    pub id: String,
    pub scope: String,
    pub title: String,
    pub summary: String,
    pub status: String,
    pub href: String,
}

/// Escapes HTML text & attribute special characters (`&`, `<`, `>`, `"`, `'`).
pub fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Allows ONLY safe media URIs (`https://`, `http://`, relative `/...`, or `data:image/`),
/// blocking `javascript:`, `vbscript:`, `data:text/html`, and protocol-relative `//evil` tricks.
pub fn is_safe_media_uri(uri: &str) -> bool {
    let t = uri.trim();
    if t.is_empty() || t.starts_with("//") {
        return false;
    }
    let low = t.to_ascii_lowercase();
    low.starts_with("https://")
        || low.starts_with("http://")
        || (t.starts_with('/') && !t.starts_with("//"))
        || low.starts_with("data:image/png;base64,")
        || low.starts_with("data:image/jpeg;base64,")
        || low.starts_with("data:image/webp;base64,")
        || low.starts_with("data:image/gif;base64,")
}

const SHARED_CSS: &str = r#"
:root{color-scheme:dark light;--bg:#0d1117;--card:#161b22;--border:#30363d;--fg:#e6edf3;--muted:#8b949e;--accent:#58a6ff;--ok:#238636;--danger:#da3633;--warn:#d29922}
@media(prefers-color-scheme:light){:root{--bg:#f6f8fa;--card:#ffffff;--border:#d0d7de;--fg:#1f2328;--muted:#656d76;--accent:#0969da;--ok:#1f883d;--danger:#cf222e;--warn:#9a6700}}
*{box-sizing:border-box}
body{margin:0;padding:24px 16px;font:15px/1.5 -apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,sans-serif;background:var(--bg);color:var(--fg)}
.wrap{max-width:780px;margin:0 auto}
.card{background:var(--card);border:1px solid var(--border);border-radius:12px;padding:18px 20px;margin-bottom:16px}
.pill{display:inline-block;font-size:12px;font-weight:600;padding:2px 9px;border-radius:999px;border:1px solid var(--border);color:var(--muted);margin-right:8px}
.digest{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:11px;color:var(--muted);word-break:break-all}
h1{font-size:21px;margin:8px 0 6px}
h2{font-size:14px;text-transform:uppercase;letter-spacing:.04em;color:var(--muted);margin:0 0 10px}
table.kv{width:100%;border-collapse:collapse}
table.kv td{padding:7px 8px;border-top:1px solid var(--border);vertical-align:top}
table.kv td.k{width:32%;font-weight:600;color:var(--muted)}
pre.md{white-space:pre-wrap;word-break:break-word;margin:0;font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:13px;background:rgba(127,127,127,.08);padding:12px;border-radius:8px}
iframe.sandboxed{width:100%;min-height:280px;border:1px solid var(--border);border-radius:8px;background:#fff}
img.media{max-width:100%;border-radius:8px;border:1px solid var(--border);display:block}
.field{margin-bottom:14px}
.field label.lbl{display:block;font-weight:600;margin-bottom:6px}
input[type=text],textarea{width:100%;padding:9px 11px;border:1px solid var(--border);border-radius:8px;background:var(--bg);color:var(--fg);font:inherit}
textarea{min-height:96px;resize:vertical}
.opt{display:flex;align-items:flex-start;gap:9px;padding:8px 10px;border:1px solid var(--border);border-radius:8px;margin-bottom:6px;cursor:pointer}
.opt small{display:block;color:var(--muted)}
.actions{display:flex;gap:10px;flex-wrap:wrap;margin-top:16px}
button{border:0;border-radius:8px;padding:10px 18px;font:600 14px/1 inherit;cursor:pointer}
button.approve{background:var(--ok);color:#fff}
button.cancel{background:transparent;color:var(--danger);border:1px solid var(--danger)}
button:disabled{opacity:.5;cursor:not-allowed}
.status{margin-top:12px;font-size:14px;font-weight:600}
.status.ok{color:var(--ok)}.status.err{color:var(--danger)}
a.row{display:block;text-decoration:none;color:inherit}
a.row:hover .card{border-color:var(--accent)}
"#;

/// Renders a standalone, zero-dependency HTML review page for a [`ReviewGate`].
///
/// Security invariants enforced unconditionally:
/// - All untrusted text is escaped with [`escape_html`].
/// - [`ReviewArtifact::SandboxedHtml`] is rendered strictly inside
///   `<iframe sandbox="" referrerpolicy="no-referrer" srcdoc="...">` (zero scripts, zero
///   same-origin, zero forms, zero top navigation).
/// - Bearer auth is read from the URL fragment (`#token=...`), immediately stripped via
///   `history.replaceState` so it never leaks in logs/Referers, or prompted locally if absent.
pub fn render_gate_html(
    gate: &ReviewGate,
    decide_endpoint: &str,
    already_decided: Option<&GateResponse>,
) -> String {
    let digest = canonical_digest(gate);
    let mut html = String::with_capacity(4096);
    pushf!(
        &mut html,
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>{title} · Review Gate</title><style>{SHARED_CSS}</style></head><body><div class=\"wrap\">",
        title = escape_html(&gate.title)
    );

    pushf!(
        &mut html,
        "<div class=\"card\">\
         <div><span class=\"pill\">{scope}</span><span class=\"pill\">{id}</span></div>\
         <h1>{title}</h1>",
        scope = escape_html(&gate.scope),
        id = escape_html(&gate.id),
        title = escape_html(&gate.title),
    );
    if !gate.summary.trim().is_empty() {
        pushf!(&mut html, "<p>{}</p>", escape_html(&gate.summary));
    }
    pushf!(
        &mut html,
        "<div class=\"digest\">Payload digest: {}</div></div>",
        escape_html(&digest)
    );

    for art in &gate.artifacts {
        match art {
            ReviewArtifact::Fields { title, rows } => {
                pushf!(
                    &mut html,
                    "<div class=\"card\"><h2>{} (Locked)</h2><table class=\"kv\">",
                    escape_html(title)
                );
                for (k, v) in rows {
                    pushf!(
                        &mut html,
                        "<tr><td class=\"k\">{}</td><td>{}</td></tr>",
                        escape_html(k),
                        escape_html(v)
                    );
                }
                html.push_str("</table></div>");
            }
            ReviewArtifact::Markdown { title, body } => {
                pushf!(
                    &mut html,
                    "<div class=\"card\"><h2>{}</h2><pre class=\"md\">{}</pre></div>",
                    escape_html(title),
                    escape_html(body)
                );
            }
            ReviewArtifact::Media {
                title,
                mime,
                uri,
                caption,
            } => {
                pushf!(
                    &mut html,
                    "<div class=\"card\"><h2>{}</h2>",
                    escape_html(title)
                );
                if is_safe_media_uri(uri) {
                    if mime.to_ascii_lowercase().starts_with("image/") {
                        pushf!(
                            &mut html,
                            "<img class=\"media\" src=\"{}\" alt=\"{}\">",
                            escape_html(uri),
                            escape_html(caption.as_deref().unwrap_or(title))
                        );
                    } else {
                        pushf!(
                            &mut html,
                            "<p><a href=\"{}\" rel=\"noopener noreferrer\">Open attachment ({})</a></p>",
                            escape_html(uri),
                            escape_html(mime)
                        );
                    }
                } else {
                    html.push_str("<p class=\"status err\">Blocked unsafe media URI scheme.</p>");
                }
                if let Some(cap) = caption {
                    pushf!(
                        &mut html,
                        "<p style=\"color:var(--muted);font-size:13px\">{}</p>",
                        escape_html(cap)
                    );
                }
                html.push_str("</div>");
            }
            ReviewArtifact::SandboxedHtml { title, html: raw } => {
                pushf!(
                    &mut html,
                    "<div class=\"card\"><h2>{} (Sandboxed Preview)</h2>\
                     <iframe class=\"sandboxed\" sandbox=\"\" referrerpolicy=\"no-referrer\" srcdoc=\"{}\"></iframe>\
                     </div>",
                    escape_html(title),
                    escape_html(raw)
                );
            }
        }
    }

    if let Some(decided) = already_decided {
        let (state, cls) = if decided.approved {
            ("Approved", "ok")
        } else if decided.is_revise() {
            ("Revision Requested", "ok")
        } else {
            ("Cancelled", "err")
        };
        pushf!(
            &mut html,
            "<div class=\"card\"><h2>Decision Recorded</h2>\
             <p class=\"status {cls}\">{state} by {}</p>",
            escape_html(&decided.responder)
        );
        if let Some(ref note) = decided.revise_note {
            pushf!(
                &mut html,
                "<pre class=\"md\">{}</pre>",
                escape_html(note)
            );
        }
        html.push_str("</div>");
    } else {
        html.push_str("<div class=\"card\" id=\"decision-card\"><h2>Your Decision</h2>");
        for field in &gate.inputs {
            render_input_field(&mut html, field);
        }
        if gate.allow_revise {
            html.push_str(
                "<div class=\"field\" style=\"margin-top:12px;padding-top:12px;border-top:1px solid var(--border)\">\
                 <label class=\"lbl\" for=\"revise_note\">Request changes (optional steer note)</label>\
                 <input type=\"text\" id=\"revise_note\" placeholder=\"e.g. Ask for next week instead\">\
                 </div>",
            );
        }
        let revise_btn = if gate.allow_revise {
            "<button type=\"button\" style=\"background:var(--warn);color:#fff\" id=\"btn-revise\">Request Changes</button>"
        } else {
            ""
        };
        pushf!(
            &mut html,
            "<div class=\"actions\">\
             <button type=\"button\" class=\"approve\" id=\"btn-approve\">{}</button>\
             {revise_btn}\
             <button type=\"button\" class=\"cancel\" id=\"btn-cancel\">{}</button>\
             </div><div class=\"status\" id=\"status\"></div></div>",
            escape_html(&gate.approve_label),
            escape_html(&gate.cancel_label),
        );

        let gate_id_js = serde_json::to_string(&gate.id).unwrap_or_else(|_| "\"\"".into());
        let digest_js = serde_json::to_string(&digest).unwrap_or_else(|_| "\"\"".into());
        let endpoint_js =
            serde_json::to_string(decide_endpoint).unwrap_or_else(|_| "\"\"".into());
        let inputs_meta_js = serde_json::to_string(&gate.inputs).unwrap_or_else(|_| "[]".into());
        pushf!(
            &mut html,
            "<script>(function(){{\
             const GATE_ID={gate_id_js},DIGEST={digest_js},ENDPOINT={endpoint_js},FIELDS={inputs_meta_js};\
             let token='';\
             if(location.hash&&location.hash.includes('token=')){{\
               const p=new URLSearchParams(location.hash.slice(1));\
               token=p.get('token')||'';\
               history.replaceState(null,'',location.pathname+location.search);\
             }}\
             if(!token){{try{{token=sessionStorage.getItem('ptz_gate_token')||'';}}catch(_){{}}}}\
             if(token&&!token.startsWith('ptz_gate_')){{try{{sessionStorage.setItem('ptz_gate_token',token);}}catch(_){{}}}}\
             function collectValues(){{\
               const out={{}};\
               for(const f of FIELDS){{\
                 if(f.kind==='text'||f.kind==='text_area'){{\
                   const el=document.getElementById('f_'+f.id);if(el)out[f.id]=el.value;\
                 }}else if(f.kind==='select'){{\
                   const el=document.querySelector('input[name=\"f_'+CSS.escape(f.id)+'\"]:checked');\
                   if(el)out[f.id]=el.value;\
                 }}else if(f.kind==='multi_select'){{\
                   const els=document.querySelectorAll('input[name=\"f_'+CSS.escape(f.id)+'\"]:checked');\
                   out[f.id]=Array.from(els).map(e=>e.value);\
                 }}else if(f.kind==='bool'){{\
                   const el=document.getElementById('f_'+f.id);if(el)out[f.id]=!!el.checked;\
                 }}\
               }}\
               return out;\
             }}\
             function setBtns(dis){{\
               ['btn-approve','btn-revise','btn-cancel'].forEach(id=>{{const b=document.getElementById(id);if(b)b.disabled=dis;}});\
             }}\
             async function submitDecision(approved,reviseNote){{\
               const st=document.getElementById('status');\
               if(reviseNote!==null&&!reviseNote.trim()){{st.className='status err';st.textContent='Enter a short note describing what to revise.';return;}}\
               if(!token){{token=prompt('Enter Hub bearer token to sign this decision:')||'';if(token&&!token.startsWith('ptz_gate_')){{try{{sessionStorage.setItem('ptz_gate_token',token);}}catch(_){{}}}}}}\
               if(!token){{st.className='status err';st.textContent='Bearer token required.';return;}}\
               setBtns(true);\
               st.className='status';st.textContent='Submitting…';\
               try{{\
                 const payload={{gate_id:GATE_ID,expected_digest:DIGEST,approved,values:approved?collectValues():{{}}}};\
                 if(reviseNote!==null)payload.revise_note=reviseNote.trim();\
                 const res=await fetch(ENDPOINT,{{\
                   method:'POST',\
                   headers:{{'Content-Type':'application/json','Authorization':'Bearer '+token}},\
                   body:JSON.stringify(payload)\
                 }});\
                 const body=await res.json().catch(()=>({{}}));\
                 if(!res.ok)throw new Error(body.error||('HTTP '+res.status));\
                 st.className='status ok';\
                 st.textContent=body.summary||(approved?'Approved & executed.':(reviseNote?'Revision requested.':'Cancelled.'));\
               }}catch(e){{\
                 st.className='status err';st.textContent='Error: '+(e.message||e);\
                 setBtns(false);\
               }}\
             }}\
             document.getElementById('btn-approve').addEventListener('click',()=>submitDecision(true,null));\
             document.getElementById('btn-cancel').addEventListener('click',()=>submitDecision(false,null));\
             const rb=document.getElementById('btn-revise');\
             if(rb)rb.addEventListener('click',()=>{{const el=document.getElementById('revise_note');submitDecision(false,el?el.value:'');}});\
             }})();</script>"
        );
    }

    html.push_str("</div></body></html>");
    html
}

fn render_input_field(html: &mut String, field: &InputField) {
    match field {
        InputField::Text {
            id,
            label,
            default,
            placeholder,
            ..
        } => {
            pushf!(
                html,
                "<div class=\"field\"><label class=\"lbl\" for=\"f_{id}\">{lbl}</label>\
                 <input type=\"text\" id=\"f_{id}\" value=\"{val}\" placeholder=\"{ph}\"></div>",
                id = escape_html(id),
                lbl = escape_html(label),
                val = escape_html(default),
                ph = escape_html(placeholder.as_deref().unwrap_or("")),
            );
        }
        InputField::TextArea {
            id,
            label,
            default,
            placeholder,
            ..
        } => {
            pushf!(
                html,
                "<div class=\"field\"><label class=\"lbl\" for=\"f_{id}\">{lbl}</label>\
                 <textarea id=\"f_{id}\" placeholder=\"{ph}\">{val}</textarea></div>",
                id = escape_html(id),
                lbl = escape_html(label),
                val = escape_html(default),
                ph = escape_html(placeholder.as_deref().unwrap_or("")),
            );
        }
        InputField::Select {
            id,
            label,
            options,
            default,
            ..
        } => {
            pushf!(
                html,
                "<div class=\"field\"><label class=\"lbl\">{}</label>",
                escape_html(label)
            );
            for opt in options {
                let checked = if default.as_deref() == Some(opt.id.as_str()) {
                    " checked"
                } else {
                    ""
                };
                pushf!(
                    html,
                    "<label class=\"opt\"><input type=\"radio\" name=\"f_{fid}\" value=\"{oid}\"{checked}>\
                     <span>{olbl}",
                    fid = escape_html(id),
                    oid = escape_html(&opt.id),
                    olbl = escape_html(&opt.label),
                );
                if let Some(ref d) = opt.detail {
                    pushf!(html, "<small>{}</small>", escape_html(d));
                }
                html.push_str("</span></label>");
            }
            html.push_str("</div>");
        }
        InputField::MultiSelect {
            id,
            label,
            options,
            default,
            ..
        } => {
            pushf!(
                html,
                "<div class=\"field\"><label class=\"lbl\">{}</label>",
                escape_html(label)
            );
            for opt in options {
                let checked = if default.iter().any(|d| d == &opt.id) {
                    " checked"
                } else {
                    ""
                };
                pushf!(
                    html,
                    "<label class=\"opt\"><input type=\"checkbox\" name=\"f_{fid}\" value=\"{oid}\"{checked}>\
                     <span>{olbl}",
                    fid = escape_html(id),
                    oid = escape_html(&opt.id),
                    olbl = escape_html(&opt.label),
                );
                if let Some(ref d) = opt.detail {
                    pushf!(html, "<small>{}</small>", escape_html(d));
                }
                html.push_str("</span></label>");
            }
            html.push_str("</div>");
        }
        InputField::Bool { id, label, default } => {
            let checked = if *default { " checked" } else { "" };
            pushf!(
                html,
                "<div class=\"field\"><label class=\"opt\">\
                 <input type=\"checkbox\" id=\"f_{id}\"{checked}><span>{lbl}</span></label></div>",
                id = escape_html(id),
                lbl = escape_html(label),
            );
        }
    }
}

/// Renders a calm centralized Decision Inbox HTML page listing all gates across scopes.
pub fn render_gates_inbox_html(title: &str, rows: &[GateInboxRow]) -> String {
    let mut html = String::with_capacity(2048);
    pushf!(
        &mut html,
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>{t}</title><style>{SHARED_CSS}</style></head><body><div class=\"wrap\">\
         <h1>{t}</h1>",
        t = escape_html(title)
    );
    if rows.is_empty() {
        html.push_str("<div class=\"card\"><p style=\"color:var(--muted)\">All caught up — no pending decisions.</p></div>");
    } else {
        for r in rows {
            pushf!(
                &mut html,
                "<a class=\"row\" href=\"{href}\"><div class=\"card\">\
                 <div><span class=\"pill\">{scope}</span><span class=\"pill\">{status}</span><span class=\"pill\">{id}</span></div>\
                 <h1 style=\"font-size:17px\">{title}</h1>\
                 <p style=\"margin:4px 0 0;color:var(--muted)\">{summary}</p></div></a>",
                href = escape_html(&r.href),
                scope = escape_html(&r.scope),
                status = escape_html(&r.status),
                id = escape_html(&r.id),
                title = escape_html(&r.title),
                summary = escape_html(&r.summary),
            );
        }
    }
    html.push_str("</div></body></html>");
    html
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandboxed_html_escapes_and_blocks_unsafe_media_schemes() {
        let gate = ReviewGate {
            id: "g-xss".into(),
            scope: "housing".into(),
            title: "<script>alert(1)</script>".into(),
            summary: "Check".into(),
            artifacts: vec![
                ReviewArtifact::Media {
                    title: "Bad".into(),
                    mime: "image/png".into(),
                    uri: "javascript:alert(1)".into(),
                    caption: None,
                },
                ReviewArtifact::SandboxedHtml {
                    title: "Untrusted".into(),
                    html: "<script>parent.document.getElementById('btn-approve').click()</script>"
                        .into(),
                },
            ],
            inputs: vec![],
            approve_label: "Approve".into(),
            cancel_label: "Cancel".into(),
            allow_revise: false,
            expires_at: None,
        };
        let rendered = render_gate_html(&gate, "/api/gates/g-xss/decide", None);
        assert!(!rendered.contains("<script>alert(1)</script>"));
        assert!(rendered.contains("Blocked unsafe media URI scheme."));
        assert!(rendered.contains("sandbox=\"\" referrerpolicy=\"no-referrer\" srcdoc=\""));
        assert!(!rendered.contains("javascript:alert(1)"));
    }
}
