//! OTP pairing over the pinned TLS connection (mirrors `copyctl` pairing).

use serde::Deserialize;

use crate::config::Config;
use crate::pinning;

#[derive(Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct ServerInfo {
    pub server_id: String,
    pub server_name: String,
    pub spki_pin: String,
    #[serde(default)]
    pub proto: i32,
}

/// Read `/pair/serverinfo` WITHOUT pinning. Only its PUBLIC fields (server id /
/// name) are used, as the SPAKE2 transcript identity; the pin it advertises is
/// never trusted — the pin comes back authenticated from the SPAKE2 exchange.
pub async fn server_info_insecure(base: &str) -> anyhow::Result<ServerInfo> {
    let url = format!("{}/pair/serverinfo", base.trim_end_matches('/'));
    let resp = pinning::insecure_client().get(url).send().await?;
    Ok(resp.error_for_status()?.json().await?)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaimResp {
    device_id: String,
    token: String,
    server_id: String,
    server_name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SpakeStartResp {
    sid: String,
    server_id: String,
    p_b: String,
    conf_b: String,
}

#[derive(Deserialize)]
struct SpakeFinishResp {
    sealed: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SpakeResult {
    device_id: String,
    token: String,
    server_id: String,
    server_name: String,
    spki_pin: String,
}

/// Pair WITHOUT an out-of-band pin via SPAKE2 (RFC 9382): the pairing code
/// `"<nameplate>-<secret>"` is the password. The server proves it knows the
/// code before we accept the SPKI pin it sends, and the device token arrives
/// sealed under the shared key — so this runs over an unauthenticated TLS
/// connection with no trust-on-first-use. Returns `(claim, pin)`.
async fn spake_claim(base: &str, code: &str, device_name: &str) -> anyhow::Result<(ClaimResp, String)> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let Some((nameplate, secret)) = code.split_once('-').filter(|(n, s)| !n.is_empty() && !s.is_empty()) else {
        anyhow::bail!("페어링 코드 형식이 아닙니다 (예: 042-12345678). 서버 핀을 직접 입력하는 방식도 가능합니다.");
    };
    let base = base.trim_end_matches('/');
    let client = pinning::insecure_client(); // unauthenticated on purpose: SPAKE2 authenticates
    let info = server_info_insecure(base).await?; // public: only the id for the transcript
    let w = crate::spake2::w(secret, &info.server_id, nameplate);
    let st = crate::spake2::State::start(crate::spake2::Role::A, device_name.as_bytes(), info.server_id.as_bytes(), w);
    let resp = client
        .post(format!("{base}/pair/spake2/start"))
        .json(&serde_json::json!({"nameplate": nameplate, "deviceName": device_name, "pA": STANDARD.encode(st.msg())}))
        .send()
        .await?;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        anyhow::bail!("pair failed (HTTP {}): {}", status.as_u16(), text.trim());
    }
    let start: SpakeStartResp = serde_json::from_str(&text)?;
    if start.server_id != info.server_id {
        anyhow::bail!("pair failed: server id changed mid-pairing");
    }
    let keys = st.finish(&STANDARD.decode(&start.p_b)?)?;
    keys.verify(crate::spake2::Role::A, &STANDARD.decode(&start.conf_b)?)?;
    let resp = client
        .post(format!("{base}/pair/spake2/finish"))
        .json(&serde_json::json!({"sid": start.sid, "confA": STANDARD.encode(keys.conf_a), "platform": std::env::consts::OS}))
        .send()
        .await?;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        anyhow::bail!("pair failed (HTTP {}): {}", status.as_u16(), text.trim());
    }
    let fin: SpakeFinishResp = serde_json::from_str(&text)?;
    let plain = crate::spake2::open_result(&keys.ke, start.sid.as_bytes(), &STANDARD.decode(&fin.sealed)?)?;
    let r: SpakeResult = serde_json::from_slice(&plain)?;
    if r.spki_pin.is_empty() {
        anyhow::bail!("pair failed: server returned no pin");
    }
    Ok((ClaimResp { device_id: r.device_id, token: r.token, server_id: r.server_id, server_name: r.server_name }, r.spki_pin))
}

/// Redeem a pairing code and return a populated [`Config`].
///
/// With `pin` (the server's SPKI pin from the admin UI / pairing QR) the claim
/// runs over a pinned connection. Without it, pairing uses SPAKE2 with the code
/// as the password ([`spake_claim`]) and learns the pin authenticated — there is
/// no trust-on-first-use path any more.
pub async fn claim(
    base: &str,
    pin: &str,
    otp: &str,
    device_name: &str,
    e2e_pass: &str,
) -> anyhow::Result<Config> {
    let (r, pin) = if pin.trim().is_empty() {
        spake_claim(base, otp.trim(), device_name).await?
    } else {
        let pin = pin.trim().to_string();
        let pin_bytes = pinning::decode_pin(&pin)?;
        let url = format!("{}/pair/claim", base.trim_end_matches('/'));
        let body = serde_json::json!({
            "otp": otp,
            "deviceName": device_name,
            "platform": std::env::consts::OS,
        });
        let resp = pinning::http_client(pin_bytes)
            .post(url)
            .json(&body)
            .send()
            .await?;
        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            anyhow::bail!("pair failed (HTTP {}): {}", status.as_u16(), text.trim());
        }
        (serde_json::from_str::<ClaimResp>(&text)?, pin)
    };
    Ok(Config {
        server_url: base.trim_end_matches('/').to_string(),
        server_name: r.server_name,
        server_id: r.server_id,
        device_id: r.device_id,
        device_name: device_name.to_string(),
        token: r.token,
        pin,
        e2e_pass: e2e_pass.to_string(),
        exclude_sensitive: true,
        sensitive_ttl_secs: 45,
        custom_patterns: Vec::new(),
        quick_panel_shortcut: crate::config::DEFAULT_QUICK_PANEL_SHORTCUT.to_string(),
        auto_clear_secs: 0,
        mark_received_sensitive: false,
        telemetry: true,
    })
}
