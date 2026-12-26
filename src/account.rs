//! Sign-in and playback preferences, as the plugin's settings page.
//!
//! The browser sign-in is PKCE with the Android application identity, the one
//! that can stream every tier. Its return address is a page of tidal.com the
//! plugin cannot receive. A Chilpa with a sign-in window stops there and hands
//! it back; in the browser it is an error page whose address the person copies,
//! and the page says so before the browser opens. The device-code sign-in needs
//! nothing copied, and the page labels it with the AAC limit the provider
//! applies to it.
//!
//! Chilpa shows about six lines of a page's text without scrolling, so every
//! step says one thing, and a notice takes the place of the step's own text.

use crate::client::{Body, Client, DEVICE_CLIENT_ID, DEVICE_CLIENT_SECRET, PKCE_CLIENT_ID, TOKEN};
use crate::i18n::{tr, tr_with};
use crate::json::{at, str_at, text};
use crate::reporting::token_urlsafe;
use crate::state::{read_or, save, Failure, Result};
use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const REDIRECT: &str = "https://tidal.com/android/login/auth";
pub const AUTHORIZE: &str = "https://login.tidal.com/authorize";
pub const DEVICE_AUTHORIZATION: &str = "https://auth.tidal.com/v1/oauth2/device_authorization";
const BROWSER_LIFETIME: Duration = Duration::from_secs(30 * 60);
const QUALITIES: [(&str, &str); 3] = [("HI_RES_LOSSLESS", "Max · Hi-Res FLAC"), ("LOSSLESS", "High · FLAC"), ("HIGH", "AAC 320 kbps")];

enum Pending {
    Browser { url: String, verifier: String, unique_key: String, state: String, expires: Instant, generation: u64 },
    Device { device_code: String, user_code: String, link: String, interval: u64, asked: Instant, expires: Instant, generation: u64 },
}

/// What the person is doing. The device code and an account that is ready have
/// no step of their own here.
#[derive(Clone, Copy, PartialEq)]
enum Step {
    Open,
    Paste,
    Quality,
}

/// What to say instead of the step's text, and whether something failed.
struct Notice {
    text: String,
    failed: bool,
}

struct Wizard {
    pending: Option<Pending>,
    step: Step,
    /// The browser is in use, not a sign-in window: there is an address to copy.
    copies: bool,
    address: String,
    revision: u64,
    /// The last page answered, without its revision.
    shown: Value,
}

impl Wizard {
    /// Back to the first step, with a sign-in page of its own.
    fn restart(&mut self, generation: u64, locale: &str) {
        self.pending = Some(browser(generation, locale));
        self.step = Step::Open;
        self.address.clear();
    }
}

/// Whether Chilpa is expected to open the page in its own window. Of its
/// packages the Flatpak carries that window, and its sandbox is told by this
/// file. A wrong guess costs nothing: an address that is handed back finishes
/// the sign-in at any step, and the browser's steps are one button away.
fn has_window() -> bool {
    Path::new("/.flatpak-info").exists()
}

pub struct Account {
    client: Arc<Client>,
    data: PathBuf,
    wizard: Mutex<Wizard>,
    preferences: Mutex<Value>,
}


fn browser(generation: u64, locale: &str) -> Pending {
    let random: Vec<u8> = (0..32).map(|_| rand::random::<u8>()).collect();
    let verifier = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random);
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let unique_key = format!("{:02x}", rand::random::<u64>());
    let state = token_urlsafe(32);
    let language = locale.chars().take(2).collect::<String>().to_uppercase();
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("response_type", "code").append_pair("redirect_uri", REDIRECT).append_pair("client_id", PKCE_CLIENT_ID)
        .append_pair("lang", if language.is_empty() { "EN" } else { &language }).append_pair("appMode", "android")
        .append_pair("client_unique_key", &unique_key).append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256").append_pair("restrict_signup", "true").append_pair("state", &state).finish();
    Pending::Browser { url: format!("{AUTHORIZE}?{query}"), verifier, unique_key, state, expires: Instant::now() + BROWSER_LIFETIME, generation }
}

/// What the person pasted: a return address, the same without its scheme, or
/// the bare code.
fn parse_return(input: &str, expected_state: &str, locale: &str) -> Result<String> {
    let cleaned: String = input.trim().trim_matches(|c: char| c == '"' || c == '\'' || c == '<' || c == '>').split_whitespace().collect();
    if cleaned.is_empty() {
        return Err(Failure::invalid(tr(locale, "Paste the address of the page that says “Page not found”.")));
    }
    let looks_like_code = !cleaned.contains(['/', '?', '=', '&', ':', '.']) && cleaned.len() >= 8;
    if looks_like_code {
        return Ok(cleaned);
    }
    let address = if cleaned.contains("://") { cleaned.clone() } else { format!("https://{cleaned}") };
    let parsed = url::Url::parse(&address).map_err(|_| Failure::invalid(tr(locale, "That is not a web address. Copy the whole address from the browser's address bar.")))?;
    let host = parsed.host_str().unwrap_or("");
    if host == "login.tidal.com" || host == "link.tidal.com" {
        return Err(Failure::invalid(tr(locale, "That is the address of the sign-in page itself. Sign in and approve access first, then copy the address of the page that says “Page not found”.")));
    }
    if host != "tidal.com" && !host.ends_with(".tidal.com") {
        return Err(Failure::invalid(tr(locale, "That address is not from Tidal. Copy the address of the page that says “Page not found”.")));
    }
    let pairs: Vec<(String, String)> = parsed.query_pairs().into_owned().collect();
    // Some deployed clients omit state; the per-attempt PKCE verifier still binds the code.
    if let Some((_, state)) = pairs.iter().find(|(name, _)| name == "state") {
        if state != expected_state {
            return Err(Failure::invalid(tr(locale, "This address belongs to an earlier sign-in. Go back to step 1, open Tidal again and copy the address of the new page.")));
        }
    }
    let codes: Vec<&String> = pairs.iter().filter(|(name, _)| name == "code").map(|(_, value)| value).collect();
    match codes.as_slice() {
        [code] if !code.is_empty() => Ok((*code).clone()),
        _ => Err(Failure::invalid(tr(locale, "This address has no sign-in code. Approve access in Tidal first, then copy the whole address of the page that says “Page not found”."))),
    }
}

impl Account {
    pub fn new(client: Arc<Client>, data: &Path) -> Account {
        let mut preferences = read_or(&data.join("preferences.json"), json!({"quality": "HI_RES_LOSSLESS"}));
        if !preferences.is_object() || !QUALITIES.iter().any(|(key, _)| at(&preferences, "quality") == key) {
            preferences = json!({"quality": "HI_RES_LOSSLESS"});
        }
        Account { client, data: data.to_path_buf(), wizard: Mutex::new(Wizard { pending: None, step: Step::Open, copies: !has_window(),
            address: String::new(), revision: 1, shown: Value::Null }),
            preferences: Mutex::new(preferences) }
    }

    pub fn quality(&self) -> String {
        text(at(&self.preferences.lock().unwrap(), "quality"))
    }

    pub fn status(&self) -> Value {
        json!({"signed_in": !self.client.user().is_empty(), "name": text(at(&self.client.session().account, "name"))})
    }

    /// The page as it is now. Its revision changes only when the page does:
    /// Chilpa asks again every few seconds while a code waits for approval.
    pub fn open(&self, locale: &str) -> Value {
        let mut wizard = self.wizard.lock().unwrap();
        let due = matches!(&wizard.pending, Some(Pending::Device { asked, interval, expires, .. })
            if asked.elapsed() >= Duration::from_secs(*interval) && Instant::now() < *expires);
        let notice = if due { self.poll_device(&mut wizard, locale).err().map(|error| Notice { text: error.message, failed: true }) } else { None };
        let page = self.render(&mut wizard, locale, notice);
        if page != wizard.shown { wizard.revision += 1; }
        Self::answer(&mut wizard, page)
    }

    pub fn reset(&self) {
        let mut wizard = self.wizard.lock().unwrap();
        wizard.pending = None;
        wizard.step = Step::Open;
        wizard.address.clear();
    }

    fn answer(wizard: &mut Wizard, page: Value) -> Value {
        let mut answer = page.clone();
        answer["revision"] = json!(wizard.revision);
        wizard.shown = page;
        answer
    }

    fn render(&self, wizard: &mut Wizard, locale: &str, mut notice: Option<Notice>) -> Value {
        let (mut fields, mut actions, mut links, mut values) = (Vec::new(), Vec::new(), Vec::new(), json!({}));
        let action = |key: &str, english: &str| json!({"key": key, "label": tr(locale, english), "fields": []});
        let signed_in = !self.client.user().is_empty();
        if signed_in {
            wizard.pending = None;
        } else {
            if wizard.step == Step::Quality { wizard.step = Step::Open; }
            let expired = match &wizard.pending {
                Some(Pending::Browser { expires, .. }) | Some(Pending::Device { expires, .. }) => Instant::now() >= *expires,
                None => false,
            };
            if expired {
                let device = matches!(wizard.pending, Some(Pending::Device { .. }));
                notice = Some(Notice { failed: true, text: if device {
                    tr(locale, "The code expired. Open Tidal to sign in, or ask for a new code.")
                } else {
                    tr(locale, "The earlier sign-in page expired. Open Tidal again: this button has a new one.")
                } });
            }
            if expired || wizard.pending.is_none() { wizard.restart(self.client.generation(), locale); }
        }
        let (identity, title, step, text);
        let mut names = if wizard.copies { vec!["Open Tidal", "Copy the address", "Quality", "Ready"] } else { vec!["Open Tidal", "Quality", "Ready"] };
        match &wizard.pending {
            _ if signed_in => {
                let chosen = self.quality();
                let device = self.client.device_session();
                let choosing = wizard.step == Step::Quality && !device;
                if device { names = vec!["Approve the code", "Ready"]; }
                let name = tr_with(locale, "Signed in as {name}", &[("name", &self.client.name())]);
                // The first action is the highlighted one, so the quality in use leads.
                let mut qualities = QUALITIES.to_vec();
                qualities.sort_by_key(|(quality, _)| *quality != chosen);
                for (quality, label) in qualities {
                    let mark = if !choosing && chosen == quality { "• " } else { "" };
                    actions.push(json!({"key": format!("quality_{quality}"), "label": format!("{mark}{label}"), "fields": []}));
                }
                if choosing {
                    (identity, title, step) = ("quality", "Choose the playback quality", names.len() - 1);
                    text = format!("{name}\n{}", tr(locale, "Tidal is connected. Each track plays in the best quality Tidal has for it, up to the one you choose here. You can change it later."));
                } else {
                    (identity, title, step) = ("done", "Tidal is connected", names.len());
                    let about = if device {
                        "This account signed in with a code, and Tidal limits it to AAC 320 kbps. For FLAC and Max, sign out and sign in with Open Tidal."
                    } else {
                        "Each track plays in the best quality Tidal has for it, up to the one you choose below."
                    };
                    text = format!("{name}\n{}\n{}", tr(locale, about),
                        tr(locale, "Next: open the “Plugin integration” tab above and choose what Tidal adds to your Albums, Tracks and Home."));
                    actions.push(json!({"key": "sign_out", "label": tr(locale, "Sign out"), "fields": [], "destructive": "account"}));
                }
            }
            Some(Pending::Device { user_code, link, .. }) => {
                names = vec!["Approve the code", "Ready"];
                (identity, title, step) = ("device", "Sign in with a code", 1);
                text = [tr_with(locale, "1. Select Open link.tidal.com. The code {code} is already filled in; if Tidal asks for it, type it.", &[("code", user_code)]),
                    tr(locale, "2. Sign in and approve access."),
                    tr(locale, "3. Come back here. Chilpa notices by itself in a few seconds."),
                    tr(locale, "Tidal limits this sign-in to AAC 320 kbps.")].join("\n");
                links.push(json!({"label": tr(locale, "Open link.tidal.com"), "url": link, "primary": true}));
                actions.push(action("poll", "Check sign-in"));
                actions.push(action("restart", "Cancel"));
            }
            Some(Pending::Browser { .. }) if wizard.step == Step::Paste => {
                (identity, title, step) = ("address", "Copy the address of the “Page not found” page", 2);
                let (select, copy) = if cfg!(target_os = "macos") { ("Cmd+A", "Cmd+C") } else { ("Ctrl+A", "Ctrl+C") };
                text = [tr(locale, "1. Go to the page that says “Page not found” and click the address bar of the browser."),
                    tr_with(locale, "2. Copy the whole address: {select}, then {copy}. It is long and starts with tidal.com/android/login", &[("select", select), ("copy", copy)]),
                    tr(locale, "3. Paste it below and press Finish sign-in.")].join("\n");
                fields.push(json!({"key": "redirect_url", "label": tr(locale, "Address of the page that says “Page not found”"),
                    "required": true, "description": "", "control": {"type": "text", "max_length": 8192}}));
                values["redirect_url"] = json!(wizard.address);
                actions.push(json!({"key": "finish", "label": tr(locale, "Finish sign-in"), "fields": ["redirect_url"]}));
                actions.push(action("back", "Back to step 1"));
            }
            Some(Pending::Browser { url, .. }) => {
                (identity, title, step) = ("browser", "Sign in to Tidal", 1);
                // A host that can open the page in its own window stops at the
                // return address and submits it as the finish action; any other
                // host opens the browser and the person pastes the address.
                links.push(json!({"label": tr(locale, "1. Open Tidal"), "url": url, "primary": true,
                    "capture": {"until": REDIRECT, "action": "finish", "field": "redirect_url"}}));
                if wizard.copies {
                    text = [tr(locale, "1. Press Open Tidal. Sign in and approve access in your browser."),
                        tr(locale, "2. Tidal ends on a page that says “Page not found”. That is normal: it worked. Leave that page open, come back here and press the second button."),
                        tr(locale, "You need a Tidal subscription. Chilpa never sees your password.")].join("\n");
                    actions.push(action("next", "2. I see “Page not found”"));
                } else {
                    text = [tr(locale, "Press Open Tidal. It opens in a window of its own: sign in there and approve access."),
                        tr(locale, "That window closes and this page continues by itself."),
                        tr(locale, "You need a Tidal subscription. Chilpa never sees your password.")].join("\n");
                    actions.push(action("next", "It opened in my browser instead"));
                }
                actions.push(action("device", "Use a code instead (AAC only)"));
            }
            None => unreachable!("a signed-out page always has a sign-in pending"),
        }
        let total = names.len();
        let done = if identity == "done" { total } else { step - 1 };
        let steps: Vec<Value> = names.iter().enumerate().map(|(index, name)| {
            let state = if index < done { "complete" } else if index + 1 == step { "current" } else { "upcoming" };
            json!({"label": tr(locale, name), "state": state})
        }).collect();
        let failed = notice.as_ref().is_some_and(|notice| notice.failed);
        let phase = if signed_in { "ready" } else if failed { "failed" } else { "pending" };
        let label = if identity == "done" { tr(locale, "Ready") }
            else { tr_with(locale, "Step {step} of {total}", &[("step", &step.to_string()), ("total", &total.to_string())]) };
        // A code that waits for approval is still asked about after a notice.
        let phase = if identity == "device" { "pending" } else { phase };
        let (content, notices) = match notice {
            Some(notice) => (vec![], vec![notice.text]),
            None => (vec![json!({"text": text})], vec![]),
        };
        let progress = if identity == "done" { json!({}) } else { json!({"done": done, "total": total}) };
        json!({"wizard": {"step": step, "total": total, "id": identity, "waiting": identity == "device",
            "title": tr(locale, title), "steps": steps},
            "progress": progress, "status": {"phase": phase, "label": label, "description": ""},
            "form": {"fields": fields, "actions": actions, "unsupported": []}, "values": values,
            "content": content, "links": links, "notices": notices})
    }

    pub fn submit(&self, params: &Value, locale: &str) -> Value {
        let mut wizard = self.wizard.lock().unwrap();
        if at(params, "revision") != &json!(wizard.revision) {
            let notice = Notice { text: tr(locale, "Settings changed. Refresh before trying again."), failed: true };
            let page = self.render(&mut wizard, locale, Some(notice));
            return Self::answer(&mut wizard, page);
        }
        wizard.revision += 1;
        let key = match params.get("action") { Some(action) => text(action), None => str_at(params, "key").to_string() };
        let notice = self.apply(&mut wizard, &key, params, locale).err().map(|error| Notice { text: error.message, failed: true });
        let page = self.render(&mut wizard, locale, notice);
        Self::answer(&mut wizard, page)
    }

    fn apply(&self, wizard: &mut Wizard, key: &str, params: &Value, locale: &str) -> Result<()> {
        match key {
            "finish" | "sign_in_return" => {
                wizard.address = text(at(at(params, "values"), "redirect_url"));
                self.finish_browser(wizard, locale)
            }
            // Only the browser leaves an address to copy.
            "next" => {
                wizard.copies = true;
                wizard.step = Step::Paste;
                Ok(())
            }
            // The same sign-in page: an address copied from it stays good.
            "back" => {
                wizard.step = Step::Open;
                Ok(())
            }
            "restart" | "sign_in" | "cancel" => {
                wizard.restart(self.client.generation(), locale);
                Ok(())
            }
            "device" => {
                wizard.address.clear();
                wizard.pending = Some(self.start_device(locale)?);
                Ok(())
            }
            "poll" => {
                self.poll_device(wizard, locale)?;
                match &wizard.pending {
                    Some(Pending::Device { expires, .. }) => {
                        let minutes = (expires.saturating_duration_since(Instant::now()).as_secs() / 60).max(1);
                        Err(Failure::new(tr_with(locale, "Tidal has not confirmed the sign-in yet. Approve it on link.tidal.com; the code stays valid for about {minutes} min.",
                            &[("minutes", &minutes.to_string())])))
                    }
                    _ => Ok(()),
                }
            }
            "sign_out" => {
                wizard.pending = None;
                wizard.step = Step::Open;
                wizard.address.clear();
                self.client.logout();
                Ok(())
            }
            key if key.starts_with("quality_") => {
                let quality = &key["quality_".len()..];
                if !QUALITIES.iter().any(|(known, _)| *known == quality) {
                    return Err(Failure::invalid("Invalid quality."));
                }
                let mut preferences = self.preferences.lock().unwrap();
                preferences["quality"] = json!(quality);
                wizard.step = Step::Open;
                save(&self.data.join("preferences.json"), &preferences).map_err(|_| Failure::new("The preference could not be saved."))
            }
            _ => Err(Failure::invalid("Unknown settings action.")),
        }
    }

    fn finish_browser(&self, wizard: &mut Wizard, locale: &str) -> Result<()> {
        let Some(Pending::Browser { verifier, unique_key, state, expires, generation, .. }) = &wizard.pending else {
            wizard.restart(self.client.generation(), locale);
            return Err(Failure::new(tr(locale, "Open Tidal first.")));
        };
        if Instant::now() >= *expires {
            wizard.restart(self.client.generation(), locale);
            return Err(Failure::new(tr(locale, "The earlier sign-in page expired. Open Tidal again: this button has a new one.")));
        }
        let code = parse_return(&wizard.address, state, locale)?;
        let form = vec![("code".into(), code), ("client_id".into(), PKCE_CLIENT_ID.into()), ("grant_type".into(), "authorization_code".into()),
            ("redirect_uri".into(), REDIRECT.into()), ("scope".into(), "r_usr+w_usr+w_sub".into()), ("code_verifier".into(), verifier.clone()),
            ("client_unique_key".into(), unique_key.clone())];
        let generation = *generation;
        let reply = self.client.send("POST", TOKEN, &[], &[], Body::Form(form), None)?;
        if (400..500).contains(&reply.status) && reply.status != 429 {
            // A code works once; the next attempt needs a new page and verifier.
            wizard.restart(self.client.generation(), locale);
            return Err(Failure::new(tr(locale, "Tidal did not accept that address. Each one works once and only for a few minutes: open Tidal again and copy the address of the new page.")));
        }
        let token = Client::checked(reply)?.json()?;
        self.client.accept(&token, generation, false)?;
        wizard.pending = None;
        wizard.step = Step::Quality;
        wizard.address.clear();
        Ok(())
    }

    fn start_device(&self, locale: &str) -> Result<Pending> {
        let form = vec![("client_id".into(), DEVICE_CLIENT_ID.into()), ("scope".into(), "r_usr w_usr w_sub".into())];
        let answer = Client::checked(self.client.send("POST", DEVICE_AUTHORIZATION, &[], &[], Body::Form(form), None)?)?.json()?;
        let (device_code, user_code) = (text(at(&answer, "deviceCode")), text(at(&answer, "userCode")));
        if device_code.is_empty() || user_code.is_empty() {
            return Err(Failure::new(tr(locale, "Tidal did not return a sign-in code. Try again.")));
        }
        let complete = text(at(&answer, "verificationUriComplete"));
        let base = if complete.is_empty() { format!("link.tidal.com/{user_code}") } else { complete };
        let link = if base.starts_with("https://") { base } else { format!("https://{}", base.trim_start_matches("http://")) };
        let link = crate::streaming::stream_url(&link).map_err(|_| Failure::new("Tidal returned an unexpected sign-in address."))?;
        let lifetime = at(&answer, "expiresIn").as_u64().unwrap_or(300).clamp(30, 3600);
        let interval = at(&answer, "interval").as_u64().unwrap_or(2).clamp(1, 30);
        Ok(Pending::Device { device_code, user_code, link, interval, asked: Instant::now(), expires: Instant::now() + Duration::from_secs(lifetime), generation: self.client.generation() })
    }

    /// Asks once whether the code was approved. While it is not, the code stays pending.
    fn poll_device(&self, wizard: &mut Wizard, locale: &str) -> Result<()> {
        let Some(Pending::Device { device_code, interval, asked, generation, .. }) = &mut wizard.pending else {
            return Err(Failure::new(tr(locale, "Ask for a code first.")));
        };
        *asked = Instant::now();
        let generation = *generation;
        let form = vec![("client_id".into(), DEVICE_CLIENT_ID.into()), ("client_secret".into(), DEVICE_CLIENT_SECRET.into()),
            ("device_code".into(), device_code.clone()), ("grant_type".into(), "urn:ietf:params:oauth:grant-type:device_code".into()),
            ("scope".into(), "r_usr w_usr w_sub".into())];
        // Chilpa waits fifteen seconds for the page.
        let reply = self.client.send("POST", TOKEN, &[], &[], Body::Form(form), Some(Duration::from_secs(8)))?;
        if reply.status == 200 {
            let token = reply.json()?;
            self.client.accept(&token, generation, true)?;
            wizard.pending = None;
            wizard.step = Step::Open;
            return Ok(());
        }
        let error = text(at(&reply.json().unwrap_or(Value::Null), "error"));
        match error.as_str() {
            "authorization_pending" => Ok(()),
            "slow_down" => {
                *interval += 2;
                Ok(())
            }
            "expired_token" => {
                wizard.restart(self.client.generation(), locale);
                Err(Failure::new(tr(locale, "The code expired. Open Tidal to sign in, or ask for a new code.")))
            }
            _ => Client::checked(reply).map(|_| ()).and(Err(Failure::new(tr(locale, "Tidal did not accept the sign-in. Try again.")))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_return_address_yields_its_code_with_or_without_the_scheme() {
        let state = "abc";
        assert_eq!(parse_return("https://tidal.com/android/login/auth?code=XYZ123&state=abc", state, "en").unwrap(), "XYZ123");
        assert_eq!(parse_return(" tidal.com/android/login/auth?code=XYZ123 \n", state, "en").unwrap(), "XYZ123");
        assert_eq!(parse_return("XYZ123ABCDEF", state, "en").unwrap(), "XYZ123ABCDEF");
    }

    #[test]
    fn the_sign_in_page_or_another_attempt_is_explained() {
        let early = parse_return("https://login.tidal.com/authorize?client_id=x", "abc", "en").unwrap_err();
        assert!(early.message.contains("sign-in page itself"));
        let other = parse_return("https://tidal.com/android/login/auth?code=1&state=zzz", "abc", "en").unwrap_err();
        assert!(other.message.contains("earlier sign-in"));
        let empty = parse_return("https://tidal.com/android/login/auth?state=abc", "abc", "es").unwrap_err();
        assert!(empty.message.contains("no trae el código"));
        assert!(parse_return("https://example.com/?code=1", "abc", "en").is_err());
    }

    #[test]
    fn the_browser_page_asks_for_s256_with_the_android_identity() {
        let Pending::Browser { url, verifier, .. } = browser(0, "es-MX") else { panic!() };
        let parsed = url::Url::parse(&url).unwrap();
        let pairs: std::collections::HashMap<String, String> = parsed.query_pairs().into_owned().collect();
        assert_eq!(pairs["client_id"], PKCE_CLIENT_ID);
        assert_eq!(pairs["redirect_uri"], REDIRECT);
        assert_eq!(pairs["lang"], "ES");
        let expected = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        assert_eq!(pairs["code_challenge"], expected);
        assert_eq!(verifier.len(), 43);
    }

    /// Answers the paths Tidal's sign-in uses: a browser code, a device code
    /// that is approved on the second question, and the account.
    fn tidal() -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let mut asked = 0;
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let (mut request, mut chunk) = (Vec::new(), [0u8; 4096]);
                let text = loop {
                    let read = stream.read(&mut chunk).unwrap_or(0);
                    request.extend_from_slice(&chunk[..read]);
                    let text = String::from_utf8_lossy(&request).to_string();
                    let length = text.to_ascii_lowercase().split("content-length: ").nth(1)
                        .and_then(|rest| rest.split("\r\n").next()?.parse::<usize>().ok()).unwrap_or(0);
                    if read == 0 || text.split_once("\r\n\r\n").is_some_and(|(_, body)| body.len() >= length) { break text; }
                };
                let (status, body) = if text.contains("device_authorization") {
                    (200, json!({"deviceCode": "D", "userCode": "ABCDE", "expiresIn": 300, "interval": 1}))
                } else if text.contains("/sessions") {
                    (200, json!({"userId": 7, "countryCode": "MX"}))
                } else if text.contains("device_code=") && { asked += 1; asked < 2 } {
                    (400, json!({"error": "authorization_pending"}))
                } else if text.contains("code=REFUSED") {
                    (400, json!({"error": "invalid_grant"}))
                } else {
                    (200, json!({"access_token": "a", "refresh_token": "r", "expires_in": 3600, "user": {"username": "Ana"}}))
                };
                let body = body.to_string();
                let _ = write!(stream, "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            }
        });
        base
    }

    /// A signed-out account, in the browser or with Chilpa's sign-in window.
    fn account(folder: &Path, copies: bool) -> Account {
        let client = Client::mocked(folder, "", tidal());
        client.logout();
        let account = Account::new(Arc::new(client), folder);
        account.wizard.lock().unwrap().copies = copies;
        account
    }

    fn press(account: &Account, page: &Value, action: &str, address: &str) -> Value {
        assert!(keys(page).contains(&action.to_string()), "{action} is not on the page: {:?}", keys(page));
        account.submit(&json!({"revision": page["revision"], "action": action, "values": {"redirect_url": address}}), "en")
    }

    fn keys(page: &Value) -> Vec<String> {
        page["form"]["actions"].as_array().unwrap().iter().map(|action| text(&action["key"])).collect()
    }

    fn states(page: &Value) -> Vec<String> {
        page["wizard"]["steps"].as_array().unwrap().iter().map(|step| text(&step["state"])).collect()
    }

    #[test]
    fn in_the_browser_the_address_is_asked_for_in_its_own_step() {
        let folder = tempfile::tempdir().unwrap();
        let account = account(folder.path(), true);
        let first = account.open("en");
        assert_eq!(first["links"][0]["primary"], true);
        assert_eq!(first["links"][0]["capture"], json!({"until": REDIRECT, "action": "finish", "field": "redirect_url"}));
        assert!(first["links"][0]["url"].as_str().unwrap().starts_with(AUTHORIZE));
        assert_eq!(first["form"]["fields"], json!([]), "nothing to paste yet");
        assert_eq!(keys(&first), ["next", "device"]);
        assert_eq!(first["status"]["label"], "Step 1 of 4");
        assert_eq!(states(&first), ["current", "upcoming", "upcoming", "upcoming"]);

        let second = press(&account, &first, "next", "");
        assert_eq!(second["form"]["fields"][0]["key"], "redirect_url");
        assert_eq!(second["links"], json!([]));
        assert_eq!(keys(&second), ["finish", "back"]);
        assert_eq!(states(&second), ["complete", "current", "upcoming", "upcoming"]);

        let wrong = press(&account, &second, "finish", "https://login.tidal.com/authorize");
        assert_eq!(wrong["status"]["phase"], "failed");
        assert!(wrong["notices"][0].as_str().unwrap().contains("sign-in page itself"));
        assert_eq!(wrong["content"], json!([]), "the notice is not pushed out of view by the step's text");
        assert_eq!(wrong["values"]["redirect_url"], "https://login.tidal.com/authorize");

        let back = press(&account, &wrong, "back", "");
        assert_eq!(back["links"][0]["url"], first["links"][0]["url"], "an address copied from it stays good");
        let second = press(&account, &back, "next", "");
        let quality = press(&account, &second, "finish", &format!("{REDIRECT}?code=GOOD"));
        assert_eq!((&quality["status"]["phase"], &quality["wizard"]["id"]), (&json!("ready"), &json!("quality")));
        assert_eq!(states(&quality), ["complete", "complete", "current", "upcoming"]);

        let ready = press(&account, &quality, "quality_LOSSLESS", "");
        assert_eq!(account.quality(), "LOSSLESS");
        assert_eq!(states(&ready), ["complete"; 4]);
        assert_eq!(keys(&ready)[0], "quality_LOSSLESS", "the quality in use is the highlighted one");
        assert!(ready["content"][0]["text"].as_str().unwrap().contains("Plugin integration"));
        let out = press(&account, &ready, "sign_out", "");
        assert_eq!(out["wizard"]["id"], "browser");
    }

    #[test]
    fn a_sign_in_window_needs_no_address_and_the_browser_stays_one_button_away() {
        let folder = tempfile::tempdir().unwrap();
        let account = account(folder.path(), false);
        let first = account.open("en");
        assert_eq!(states(&first), ["current", "upcoming", "upcoming"]);
        let second = press(&account, &first, "next", "");
        assert_eq!(states(&second).len(), 4);
        let first = press(&account, &second, "back", "");
        // Chilpa hands the address back as this action, whatever step is shown.
        let done = account.submit(&json!({"revision": first["revision"], "action": "finish",
            "values": {"redirect_url": format!("{REDIRECT}?code=GOOD")}}), "en");
        assert_eq!(done["wizard"]["id"], "quality");
    }

    #[test]
    fn a_refused_address_starts_over_with_a_new_page() {
        let folder = tempfile::tempdir().unwrap();
        let account = account(folder.path(), true);
        let first = account.open("en");
        let second = press(&account, &first, "next", "");
        let again = press(&account, &second, "finish", &format!("{REDIRECT}?code=REFUSED"));
        assert_eq!((&again["wizard"]["id"], &again["status"]["phase"]), (&json!("browser"), &json!("failed")));
        assert_ne!(again["links"][0]["url"], first["links"][0]["url"]);
    }

    #[test]
    fn an_approved_code_finishes_when_chilpa_asks_for_the_page() {
        let folder = tempfile::tempdir().unwrap();
        let account = account(folder.path(), true);
        let first = account.open("en");
        let code = press(&account, &first, "device", "");
        assert_eq!((&code["wizard"]["waiting"], &code["status"]["phase"]), (&json!(true), &json!("pending")));
        assert!(code["content"][0]["text"].as_str().unwrap().contains("ABCDE"));
        assert_eq!(account.open("en"), code, "asked again too soon, the page is the same one");
        std::thread::sleep(Duration::from_millis(1100));
        assert_eq!(account.open("en"), code, "not approved yet, and its revision still stands");
        std::thread::sleep(Duration::from_millis(1100));
        let done = account.open("en");
        assert_eq!((&done["wizard"]["id"], &done["wizard"]["waiting"]), (&json!("done"), &json!(false)));
        assert!(done["content"][0]["text"].as_str().unwrap().contains("AAC 320"));
        assert_eq!(states(&done), ["complete"; 2]);
    }

    #[test]
    fn a_stale_action_is_refused_and_the_page_follows_the_language() {
        let folder = tempfile::tempdir().unwrap();
        let account = account(folder.path(), true);
        assert_eq!(account.open("en")["wizard"]["title"], "Sign in to Tidal");
        let spanish = account.open("es-MX");
        assert_eq!(spanish["wizard"]["title"], "Inicia sesión en Tidal");
        assert_eq!(spanish["wizard"]["steps"][3]["label"], "Listo");
        let stale = account.submit(&json!({"revision": 1, "action": "next"}), "en");
        assert!(stale["notices"][0].as_str().unwrap().contains("Refresh"));
        assert_eq!(stale["wizard"]["id"], "browser");
    }
}
