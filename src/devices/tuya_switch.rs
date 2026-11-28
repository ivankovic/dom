/*  This file is part of the Dom smarthome app.
 *
 *  Copyright © 2026 Marko Ivankovic
 *
 *  This is anti-capitalist software, released for free use by individuals and
 *  organizations that do not operate by capitalist principles. Use is permitted
 *  by individuals working for themselves, non-profits, educational institutions,
 *  and organizations whose owners are all workers with equal equity and vote —
 *  and is not permitted to law enforcement or the military.
 *
 *  Licensed under the Anti-Capitalist Software License v1.4. See the LICENSE
 *  file for the full terms and conditions, which you must satisfy to have any
 *  licence at all.
 *
 *  Source Code: https://github.com/ivankovic/dom
 *
 *  THE SOFTWARE IS PROVIDED "AS IS", WITHOUT EXPRESS OR IMPLIED WARRANTY OF ANY
 *  KIND. IN NO EVENT SHALL THE AUTHORS BE LIABLE FOR ANY CLAIM, DAMAGES OR
 *  OTHER LIABILITY ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR
 *  THE USE OR OTHER DEALINGS IN THE SOFTWARE.
 */

//! A Tuya WiFi switch, spoken to directly on the LAN — Hombli sells these.
//!
//! Hombli, like dozens of other brands, ships Tuya's WiFi module with its own
//! app on top. The module listens on TCP [`API_PORT`] and speaks Tuya's local
//! protocol, version 3.3 on the ones in this house (checked on the wire: the
//! frames carry a CRC32, where 3.4 and later carry an HMAC and ignore anything
//! unauthenticated). No cloud is involved once Dom has the two things a device
//! will not tell anyone who asks: its **device ID** and its **local key**. Both
//! come from Tuya's cloud, once, and reach Dom through [`KEYS_FILE`] — see
//! [`parse_keys_file`].
//!
//! The protocol, as much of it as a switch needs:
//!
//! - A **frame** is `0x000055AA`, a sequence number, a command, a length, the
//!   payload, a CRC32 of everything before it, and `0x0000AA55`. Frames from the
//!   device carry a 4-byte return code ahead of the payload. See
//!   [`encode_frame`] and [`decode_frame`].
//! - The **payload** is JSON encrypted with AES-128-ECB under the local key,
//!   PKCS#7-padded. Every command except a status query also carries a
//!   plaintext `"3.3"` header in front of the ciphertext.
//! - **State** is a map of numbered data points ("DPs"). DP 1 is the relay on
//!   every Tuya switch. Plugs that meter add DP 18 (current, mA), 19 (power,
//!   tenths of a watt) and 20 (voltage, tenths of a volt); a plain switch has
//!   none of them, so [`Report`] carries power as an `Option` rather than
//!   inventing a zero.
//!
//! Two things are less obvious than they look:
//!
//! - **Some firmware refuses the status query.** It answers
//!   `"json obj data unvalid"` — Tuya's spelling — and wants the query sent as
//!   a control command naming the DPs to report instead. Called "device22" in
//!   the community tools, after the 22-character device IDs it first appeared
//!   with. [`fetch_report`] tries the ordinary query and falls back.
//! - **A relay command is confirmed, not assumed**, for the reason
//!   `mystrom_switch::set_relay` gives: a timer firing is marked done once the
//!   command returns `Ok`. The device acknowledges the command and then pushes
//!   its new state; [`set_relay`] waits for a state with DP 1 where it was
//!   asked to be.
//!
//! These modules accept very few simultaneous connections — often one. Dom
//! opens a connection per operation and closes it, so a poll and a relay
//! command at the same moment can collide; the loser fails and is retried like
//! any other failure. Polling is slower than the other devices for the same
//! reason ([`DEFAULT_POLL_SECS`]): the ESP-class chip in these is not a server.
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use aes::Aes128;
use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit, generic_array::GenericArray};
use anyhow::Context;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::{Row, SqlitePool};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout_at};

use crate::app::{ConnStatus, SharedState, SwitchReading};
use crate::devices::ts;
use crate::fingerprint::Fingerprint;

pub const NAME: &str = "Tuya WiFi Switch";
/// The `Devices.type` value for these.
pub const TYPE: &str = "tuya_switch";
pub const API_PORT: u16 = 6668;
/// Five seconds rather than the two every other device gets. See the module
/// docs: one connection at a time, on a small chip, and a relay command has to
/// find the port free.
const DEFAULT_POLL_SECS: i64 = 5;

/// Where Dom looks for device IDs and local keys, beside `db.sqlite`.
///
/// The file `tinytuya wizard` writes as `devices.json`, renamed so that it
/// says whose it is. Read on every discovery cycle, so a re-paired device's
/// new key is picked up without a restart. See [`parse_keys_file`].
pub const KEYS_FILE: &str = "tuya-devices.json";

/// The only protocol version spoken here. See the module docs.
const VERSION: &str = "3.3";

const PREFIX: u32 = 0x0000_55AA;
const SUFFIX: u32 = 0x0000_AA55;
/// Header (prefix, sequence, command, length) ahead of the payload.
const HEADER_LEN: usize = 16;
/// CRC and suffix after it.
const TRAILER_LEN: usize = 8;
/// Largest payload a frame may claim. A switch's state is a few hundred bytes;
/// this rules out a length field that would have us buffer without end.
const MAX_PAYLOAD: usize = 16 * 1024;

const CMD_CONTROL: u32 = 0x07;
const CMD_DP_QUERY: u32 = 0x0a;
const CMD_CONTROL_NEW: u32 = 0x0d;

/// What a device answers to a status query it does not support. Tuya's
/// spelling, matched exactly.
const DATA_UNVALID: &str = "data unvalid";

/// The DPs a "device22" query names. Asking for one a device lacks is harmless;
/// it reports the ones it has.
const QUERY_DPS: [&str; 6] = ["1", "9", "17", "18", "19", "20"];

/// How long one whole exchange — connect, send, every reply — may take.
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(5);

/// Tuya's name for the relay DP.
const DP_RELAY: &str = "1";
const DP_CURRENT_MA: &str = "18";
const DP_POWER_DECIWATT: &str = "19";
const DP_VOLTAGE_DECIVOLT: &str = "20";

/// Port 6668 open and no web server: nothing else here looks like that.
///
/// A Tuya module listens on 6668 and nothing else — no HTTP, no SSH — and the
/// three in this house answer exactly that. Requiring port 80 to be closed
/// keeps anything with a web interface that also happens to open 6668 (an IRC
/// daemon would) out of it.
pub fn detect(fp: &Fingerprint) -> bool {
    fp.open_ports.contains(&API_PORT) && !fp.open_ports.contains(&80)
}

// ── Credentials ───────────────────────────────────────────────────────────────

/// What a device will not tell anyone who asks.
#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    pub device_id: String,
    local_key: [u8; 16],
}

/// Not derived: the key would end up in a log line.
impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("device_id", &self.device_id)
            .finish_non_exhaustive()
    }
}

impl Credentials {
    /// A local key is sixteen characters, used as the AES key byte for byte.
    pub fn new(device_id: &str, local_key: &str) -> anyhow::Result<Self> {
        let device_id = device_id.trim();
        if device_id.is_empty() {
            anyhow::bail!("the device ID is empty");
        }
        let local_key: [u8; 16] = local_key.as_bytes().try_into().map_err(|_| {
            anyhow::anyhow!(
                "a local key is 16 characters, and this one is {}",
                local_key.len()
            )
        })?;
        Ok(Self {
            device_id: device_id.to_string(),
            local_key,
        })
    }

    pub fn local_key(&self) -> &str {
        // Built only from a `&str` of exactly 16 bytes.
        std::str::from_utf8(&self.local_key).unwrap_or_default()
    }
}

// ── Encryption ────────────────────────────────────────────────────────────────

/// AES-128-ECB with PKCS#7 padding, which is what Tuya 3.3 uses.
///
/// ECB is a poor mode, and it is not a choice made here: it is the protocol.
fn encrypt(key: &[u8; 16], plain: &[u8]) -> Vec<u8> {
    let cipher = Aes128::new(GenericArray::from_slice(key));
    let pad = 16 - plain.len() % 16;
    let mut out = Vec::with_capacity(plain.len() + pad);
    out.extend_from_slice(plain);
    out.extend(std::iter::repeat_n(pad as u8, pad));
    for block in out.as_chunks_mut::<16>().0 {
        cipher.encrypt_block(GenericArray::from_mut_slice(&mut block[..]));
    }
    out
}

/// The inverse of [`encrypt`]. A wrong key does not fail AES — it produces
/// noise — so bad padding is how a wrong key shows itself, and the error says
/// so.
fn decrypt(key: &[u8; 16], data: &[u8]) -> anyhow::Result<Vec<u8>> {
    if data.is_empty() || !data.len().is_multiple_of(16) {
        anyhow::bail!(
            "{} encrypted bytes is not a whole number of blocks",
            data.len()
        );
    }
    let cipher = Aes128::new(GenericArray::from_slice(key));
    let mut out = data.to_vec();
    for block in out.as_chunks_mut::<16>().0 {
        cipher.decrypt_block(GenericArray::from_mut_slice(&mut block[..]));
    }
    let pad = usize::from(*out.last().unwrap_or(&0));
    let valid = (1..=16).contains(&pad)
        && out.len() >= pad
        && out[out.len() - pad..]
            .iter()
            .all(|b| usize::from(*b) == pad);
    if !valid {
        anyhow::bail!(
            "the reply did not decrypt — the local key is wrong (re-pairing the \
             device in its app gives it a new one)"
        );
    }
    out.truncate(out.len() - pad);
    Ok(out)
}

// ── Framing ───────────────────────────────────────────────────────────────────

/// One frame, as read off the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Frame {
    cmd: u32,
    /// Only frames from the device have one; `None` on a frame we sent.
    retcode: Option<u32>,
    payload: Vec<u8>,
}

fn encode_frame(seq: u32, cmd: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len() + TRAILER_LEN);
    out.extend_from_slice(&PREFIX.to_be_bytes());
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&cmd.to_be_bytes());
    out.extend_from_slice(&((payload.len() + TRAILER_LEN) as u32).to_be_bytes());
    out.extend_from_slice(payload);
    let crc = crc32fast::hash(&out);
    out.extend_from_slice(&crc.to_be_bytes());
    out.extend_from_slice(&SUFFIX.to_be_bytes());
    out
}

fn be_u32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// Reads one frame from the front of `buf`, as sent by a device.
///
/// `Ok(None)` while the frame is still incomplete; `Ok(Some((frame, used)))`
/// once it is whole, `used` being how many bytes of `buf` it took. Anything
/// malformed is an error rather than a resynchronisation attempt: the
/// connection is about to be closed anyway, and the next poll starts clean.
///
/// A device's frame carries a return code ahead of the payload. Whether a
/// given frame has one is not marked anywhere in it; the community tools all
/// make the same judgement — a return code is a small number, so its top three
/// bytes are zero — and so does this.
fn decode_frame(buf: &[u8]) -> anyhow::Result<Option<(Frame, usize)>> {
    if buf.len() < HEADER_LEN {
        return Ok(None);
    }
    if be_u32(&buf[0..4]) != PREFIX {
        anyhow::bail!("not a Tuya frame (prefix {:08x})", be_u32(&buf[0..4]));
    }
    let cmd = be_u32(&buf[8..12]);
    let len = be_u32(&buf[12..16]) as usize;
    if !(TRAILER_LEN..=MAX_PAYLOAD + TRAILER_LEN + 4).contains(&len) {
        anyhow::bail!("a frame claiming {len} bytes");
    }
    let total = HEADER_LEN + len;
    if buf.len() < total {
        return Ok(None);
    }
    let frame = &buf[..total];
    let crc_at = total - TRAILER_LEN;
    if be_u32(&frame[total - 4..]) != SUFFIX {
        anyhow::bail!("a frame without its suffix");
    }
    let crc = be_u32(&frame[crc_at..crc_at + 4]);
    if crc32fast::hash(&frame[..crc_at]) != crc {
        anyhow::bail!("a frame whose CRC does not match");
    }
    let body = &frame[HEADER_LEN..crc_at];
    let (retcode, payload) = if body.len() >= 4 && body[0..3] == [0, 0, 0] {
        (Some(be_u32(&body[0..4])), body[4..].to_vec())
    } else {
        (None, body.to_vec())
    };
    Ok(Some((
        Frame {
            cmd,
            retcode,
            payload,
        },
        total,
    )))
}

/// The plaintext `"3.3"` and twelve zero bytes that every command but a status
/// query carries ahead of its ciphertext, and that the device puts on its own
/// pushed state.
fn version_header() -> [u8; 15] {
    let mut h = [0u8; 15];
    h[..3].copy_from_slice(VERSION.as_bytes());
    h
}

/// The encrypted payload of a command to the device.
fn command_payload(creds: &Credentials, cmd: u32, json: &Value) -> Vec<u8> {
    let encrypted = encrypt(&creds.local_key, json.to_string().as_bytes());
    if cmd == CMD_DP_QUERY {
        encrypted
    } else {
        let mut out = version_header().to_vec();
        out.extend_from_slice(&encrypted);
        out
    }
}

/// What a device's frame says, decrypted.
#[derive(Debug, PartialEq)]
enum Reply {
    /// An acknowledgement with nothing in it.
    Empty,
    /// JSON — a state report, normally.
    Json(Value),
    /// Plain text, which is how a device reports an error.
    Text(String),
}

fn decode_payload(creds: &Credentials, payload: &[u8]) -> anyhow::Result<Reply> {
    let mut p = payload;
    if p.starts_with(VERSION.as_bytes()) && p.len() >= 15 {
        p = &p[15..];
    }
    if p.is_empty() {
        return Ok(Reply::Empty);
    }
    // Some firmware sends its errors unencrypted.
    let plain = if p.len().is_multiple_of(16) {
        decrypt(&creds.local_key, p)?
    } else {
        p.to_vec()
    };
    let text = String::from_utf8_lossy(&plain).trim().to_string();
    if text.starts_with('{') {
        return serde_json::from_str(&text)
            .map(Reply::Json)
            .context("the device's reply is not JSON");
    }
    Ok(Reply::Text(text))
}

/// The DPs in a state report: `dps` at the top level on a switch, under
/// `data` on firmware that reports through a gateway layout.
fn dps_of(json: &Value) -> Option<&Map<String, Value>> {
    json.get("dps")
        .or_else(|| json.get("data").and_then(|d| d.get("dps")))
        .and_then(Value::as_object)
}

// ── Talking to a device ───────────────────────────────────────────────────────

struct Connection {
    stream: TcpStream,
    buf: Vec<u8>,
    seq: u32,
    deadline: Instant,
}

impl Connection {
    async fn open(ip: IpAddr, port: u16) -> anyhow::Result<Self> {
        let deadline = Instant::now() + EXCHANGE_TIMEOUT;
        let stream = timeout_at(deadline, TcpStream::connect(SocketAddr::new(ip, port)))
            .await
            .context("connect timeout")?
            .context("connect failed")?;
        Ok(Self {
            stream,
            buf: Vec::new(),
            seq: 0,
            deadline,
        })
    }

    async fn send(&mut self, creds: &Credentials, cmd: u32, json: &Value) -> anyhow::Result<()> {
        self.seq = self.seq.wrapping_add(1);
        let frame = encode_frame(self.seq, cmd, &command_payload(creds, cmd, json));
        timeout_at(self.deadline, self.stream.write_all(&frame))
            .await
            .context("send timeout")?
            .context("send")
    }

    /// The next whole frame, within the exchange's deadline.
    async fn next_frame(&mut self) -> anyhow::Result<Frame> {
        loop {
            if let Some((frame, used)) = decode_frame(&self.buf)? {
                self.buf.drain(..used);
                return Ok(frame);
            }
            let mut chunk = [0u8; 1024];
            let n = timeout_at(self.deadline, self.stream.read(&mut chunk))
                .await
                .context("the device did not answer in time")?
                .context("read failed")?;
            if n == 0 {
                anyhow::bail!("the device closed the connection");
            }
            self.buf.extend_from_slice(&chunk[..n]);
        }
    }

    /// Reads frames until one carries DPs, and returns them.
    ///
    /// An acknowledgement or a heartbeat on the way is skipped; an error the
    /// device states is returned as one, with its own words.
    async fn next_dps(&mut self, creds: &Credentials) -> anyhow::Result<Map<String, Value>> {
        loop {
            let frame = self.next_frame().await?;
            let reply = decode_payload(creds, &frame.payload)?;
            match reply {
                Reply::Json(json) => {
                    if let Some(dps) = dps_of(&json) {
                        return Ok(dps.clone());
                    }
                }
                Reply::Text(text) => anyhow::bail!("the device answered: {text}"),
                Reply::Empty => {
                    if let Some(code) = frame.retcode.filter(|c| *c != 0) {
                        anyhow::bail!(
                            "the device refused command {:#04x} (code {code})",
                            frame.cmd
                        );
                    }
                }
            }
        }
    }
}

fn unix_time() -> String {
    Utc::now().timestamp().to_string()
}

fn query_json(creds: &Credentials) -> Value {
    let id = &creds.device_id;
    json!({ "gwId": id, "devId": id, "uid": id, "t": unix_time() })
}

fn control_json(creds: &Credentials, dps: Value) -> Value {
    let id = &creds.device_id;
    json!({ "devId": id, "uid": id, "t": unix_time(), "dps": dps })
}

/// A switch's state, from its DPs.
#[derive(Debug, Clone)]
pub struct Report {
    pub relay: bool,
    /// `None` on a switch that does not meter — not zero.
    pub power_w: Option<f64>,
    pub voltage_v: Option<f64>,
    pub current_a: Option<f64>,
    /// Every DP as reported, for the log: which ones exist is how a model is
    /// told apart, and the scales above are Hombli's plugs' scales.
    pub dps: Map<String, Value>,
}

impl Report {
    fn from_dps(dps: Map<String, Value>) -> anyhow::Result<Self> {
        let relay = dps
            .get(DP_RELAY)
            .and_then(Value::as_bool)
            .context("the device reported no relay state (DP 1)")?;
        let scaled =
            |dp: &str, divisor: f64| dps.get(dp).and_then(Value::as_f64).map(|v| v / divisor);
        Ok(Self {
            relay,
            power_w: scaled(DP_POWER_DECIWATT, 10.0),
            voltage_v: scaled(DP_VOLTAGE_DECIVOLT, 10.0),
            current_a: scaled(DP_CURRENT_MA, 1000.0),
            dps,
        })
    }
}

/// Reads the switch's state. See the module docs for the "device22" fallback.
pub async fn fetch_report(ip: IpAddr, port: u16, creds: &Credentials) -> anyhow::Result<Report> {
    let mut conn = Connection::open(ip, port).await?;
    conn.send(creds, CMD_DP_QUERY, &query_json(creds)).await?;
    let dps = match conn.next_dps(creds).await {
        Err(e) if format!("{e:#}").contains(DATA_UNVALID) => {
            let named: Map<String, Value> = QUERY_DPS
                .iter()
                .map(|dp| (dp.to_string(), Value::Null))
                .collect();
            conn.send(
                creds,
                CMD_CONTROL_NEW,
                &control_json(creds, Value::Object(named)),
            )
            .await?;
            conn.next_dps(creds).await?
        }
        other => other?,
    };
    Report::from_dps(dps)
}

/// Switches the relay, and returns only once the device reports it switched.
pub async fn set_relay(ip: IpAddr, port: u16, creds: &Credentials, on: bool) -> anyhow::Result<()> {
    let mut conn = Connection::open(ip, port).await?;
    conn.send(
        creds,
        CMD_CONTROL,
        &control_json(creds, json!({ DP_RELAY: on })),
    )
    .await?;
    loop {
        let dps = conn.next_dps(creds).await?;
        if dps.get(DP_RELAY).and_then(Value::as_bool) == Some(on) {
            return Ok(());
        }
    }
}

// ── The keys file ─────────────────────────────────────────────────────────────

/// One device in [`KEYS_FILE`].
///
/// The shape `tinytuya wizard` writes; anything else in it is ignored, and so
/// is an entry without an ID and a key.
#[derive(Debug, Clone, Deserialize)]
pub struct KeyEntry {
    pub id: String,
    pub key: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub mac: Option<String>,
    #[serde(default)]
    pub ip: Option<String>,
    #[serde(default)]
    pub version: Option<Value>,
}

/// Parses [`KEYS_FILE`]: a JSON array of [`KeyEntry`].
pub fn parse_keys_file(text: &str) -> anyhow::Result<Vec<KeyEntry>> {
    let raw: Vec<Value> = serde_json::from_str(text).context("not a JSON array")?;
    Ok(raw
        .into_iter()
        .filter_map(|v| serde_json::from_value::<KeyEntry>(v).ok())
        .filter(|e| !e.id.trim().is_empty() && !e.key.is_empty())
        .collect())
}

/// Reads [`KEYS_FILE`] from the working directory. A missing file is no keys,
/// silently — it is the normal state of an installation without Tuya devices.
/// A file that does not parse is no keys too, said in the log.
pub fn load_keys_file() -> Vec<KeyEntry> {
    let text = match std::fs::read_to_string(KEYS_FILE) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => {
            log::warn!("could not read {KEYS_FILE}: {e}");
            return Vec::new();
        }
    };
    match parse_keys_file(&text) {
        Ok(entries) => entries,
        Err(e) => {
            log::warn!("ignoring {KEYS_FILE}: {e:#}");
            Vec::new()
        }
    }
}

/// `AA:BB:…` regardless of how it was written.
fn normalise_mac(mac: &str) -> String {
    mac.trim().replace('-', ":").to_uppercase()
}

/// The entry for the device at `ip` whose MAC is `mac`: by MAC when there is
/// one, since a DHCP lease moves and the hardware does not, and by address
/// only when the entry has no MAC to match on.
pub fn entry_for<'a>(
    entries: &'a [KeyEntry],
    ip: IpAddr,
    mac: Option<&str>,
) -> Option<&'a KeyEntry> {
    let mac = mac.map(normalise_mac);
    entries
        .iter()
        .find(|e| match (e.mac.as_deref(), mac.as_deref()) {
            (Some(theirs), Some(ours)) => normalise_mac(theirs) == ours,
            (Some(_), None) => false,
            (None, _) => e.ip.as_deref().and_then(|s| s.parse::<IpAddr>().ok()) == Some(ip),
        })
}

/// Stores the device ID and key the keys file holds for the device at `ip`.
///
/// Returns whether anything changed, so a file left in place is not reported
/// as a fresh import every five minutes. An entry whose key is not a usable
/// key is refused here, in the log, rather than stored to fail on every poll.
pub async fn apply_keys(
    pool: &SqlitePool,
    ip: IpAddr,
    mac: Option<&str>,
    entries: &[KeyEntry],
) -> anyhow::Result<bool> {
    let Some(entry) = entry_for(entries, ip, mac) else {
        return Ok(false);
    };
    let label = entry.name.as_deref().unwrap_or(&entry.id);
    if let Some(version) = &entry.version {
        let version = version.to_string().trim_matches('"').to_string();
        if !version.is_empty() && version != VERSION {
            log::warn!(
                "{KEYS_FILE}: {label} at {ip} speaks Tuya {version}; Dom speaks only {VERSION}"
            );
        }
    }
    let creds = match Credentials::new(&entry.id, &entry.key) {
        Ok(creds) => creds,
        Err(e) => {
            log::warn!("{KEYS_FILE}: not using the entry for {label} at {ip}: {e:#}");
            return Ok(false);
        }
    };
    let result = sqlx::query(
        "UPDATE Devices SET remote_id = ?, api_key = ?
         WHERE ip = ? AND type = ?
           AND (remote_id IS NOT ? OR api_key IS NOT ?)",
    )
    .bind(&creds.device_id)
    .bind(creds.local_key())
    .bind(ip.to_string())
    .bind(TYPE)
    .bind(&creds.device_id)
    .bind(creds.local_key())
    .execute(pool)
    .await?;
    let changed = result.rows_affected() > 0;
    if changed {
        log::info!("{KEYS_FILE}: stored the device ID and local key for {label} at {ip}");
    }
    Ok(changed)
}

// ── Database ──────────────────────────────────────────────────────────────────

pub struct DeviceRecord {
    pub id: i64,
    pub ip: IpAddr,
    pub port: u16,
    pub poll_interval_secs: i64,
    pub label: Option<String>,
    /// `None` until the keys file has supplied them; nothing polls it before.
    pub credentials: Option<Credentials>,
}

/// See `mystrom_switch::save_device`.
pub async fn save_device(
    pool: &SqlitePool,
    ip: IpAddr,
    name: &str,
    fingerprint: Option<&str>,
) -> anyhow::Result<()> {
    crate::db::upsert_device(pool, TYPE, name, ip, DEFAULT_POLL_SECS, fingerprint).await
}

fn credentials_of(device_id: Option<String>, local_key: Option<String>) -> Option<Credentials> {
    Credentials::new(&device_id?, &local_key?).ok()
}

pub async fn load_all(pool: &SqlitePool) -> anyhow::Result<Vec<DeviceRecord>> {
    let rows = sqlx::query(
        "SELECT id, ip, poll_interval_secs, label, remote_id, api_key
         FROM Devices WHERE type = ?",
    )
    .bind(TYPE)
    .fetch_all(pool)
    .await?;

    let mut out = Vec::new();
    for row in rows {
        let ip_str: String = row.get("ip");
        // Skipped rather than `?`: see `mystrom_switch::load_all`.
        let Ok(ip) = ip_str.parse::<IpAddr>() else {
            log::warn!("ignoring a {NAME} row whose address does not parse: {ip_str:?}");
            continue;
        };
        out.push(DeviceRecord {
            id: row.get("id"),
            ip,
            port: API_PORT,
            poll_interval_secs: row.get("poll_interval_secs"),
            label: row.get("label"),
            credentials: credentials_of(row.get("remote_id"), row.get("api_key")),
        });
    }
    Ok(out)
}

/// The credentials stored for the device with this id, if any are usable.
pub async fn load_credentials(
    pool: &SqlitePool,
    device_id: i64,
) -> anyhow::Result<Option<Credentials>> {
    let row: Option<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT remote_id, api_key FROM Devices WHERE id = ?")
            .bind(device_id)
            .fetch_optional(pool)
            .await?;
    Ok(row.and_then(|(id, key)| credentials_of(id, key)))
}

// ── Storage ───────────────────────────────────────────────────────────────────

/// Writes everything one poll produced, as a single transaction — see
/// `mystrom_switch::write_poll`. A switch that does not meter writes nothing:
/// it has no measurement to keep, and its relay state lives in `App`.
async fn write_poll(
    pool: &SqlitePool,
    device_id: i64,
    curr_power_w: Option<f64>,
    prev: Option<(f64, DateTime<Utc>)>,
    poll_time: DateTime<Utc>,
    poll_interval_secs: u64,
) -> anyhow::Result<()> {
    let Some(power) = curr_power_w else {
        return Ok(());
    };
    let t = ts(poll_time);
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO RawDeviceMeasurements (device_id, timestamp, metric, value)
         VALUES (?, ?, 'power', ?)",
    )
    .bind(device_id)
    .bind(&t)
    .bind(power)
    .execute(&mut *tx)
    .await?;
    if let Some((prev_power, prev_t)) = prev {
        let dt_ms = (poll_time - prev_t).num_milliseconds();
        if dt_ms > 0 && dt_ms <= crate::devices::max_integration_gap_ms(poll_interval_secs) {
            let energy_ws = (prev_power + power) / 2.0 * (dt_ms as f64 / 1000.0);
            sqlx::query(
                "INSERT INTO Energy (device_id, timestamp, resolution, metric, energy_ws)
                 VALUES (?, ?, '2s', 'power', ?)",
            )
            .bind(device_id)
            .bind(&t)
            .bind(energy_ws)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

// ── Poll loop ─────────────────────────────────────────────────────────────────

/// Polls a switch whose credentials are known; `main` spawns this only then.
///
/// The credentials are re-read after a failed poll, which is what a re-paired
/// device looks like from here: its key changes, every reply stops decrypting,
/// and the keys file carries the new one in at the next discovery cycle.
pub async fn poll_loop(pool: SqlitePool, device: DeviceRecord, state: SharedState) {
    let Some(mut creds) = device.credentials.clone() else {
        return;
    };
    let mut ticker = crate::devices::PollTicker::new(device.id, device.poll_interval_secs);
    let mut prev: Option<(f64, DateTime<Utc>)> = None;
    let mut failures: u32 = 0;
    let mut logged_dps = false;

    loop {
        ticker.tick(&pool).await;
        let poll_time = Utc::now();

        match fetch_report(device.ip, device.port, &creds).await {
            Ok(report) => {
                if !logged_dps {
                    log::info!(
                        "{NAME} {} reports DPs {}",
                        device.ip,
                        Value::Object(report.dps.clone())
                    );
                    logged_dps = true;
                }
                match write_poll(
                    &pool,
                    device.id,
                    report.power_w,
                    prev,
                    poll_time,
                    ticker.secs(),
                )
                .await
                {
                    Ok(()) => crate::devices::note_write_ok(&state),
                    Err(e) => crate::devices::note_write_failure(
                        &state,
                        &format!("Tuya {}", device.ip),
                        &e,
                    ),
                }

                failures = 0;
                prev = report.power_w.map(|p| (p, poll_time));
                let mut app = state.write().unwrap();
                app.switch_readings.insert(
                    device.ip,
                    SwitchReading {
                        power_w: report.power_w,
                        relay_on: report.relay,
                        temperature_c: None,
                        updated_at: poll_time,
                    },
                );
                app.conn_status.insert(device.ip, ConnStatus::Online);
                app.last_error.remove(&device.ip);
            }
            Err(e) => {
                failures = failures.saturating_add(1);
                prev = None;
                if let Ok(Some(fresh)) = load_credentials(&pool, device.id).await
                    && fresh != creds
                {
                    log::info!("{NAME} {}: using its newly stored key", device.ip);
                    creds = fresh;
                }
                if crate::devices::handle_poll_failure(
                    &pool,
                    &state,
                    device.id,
                    device.ip,
                    failures,
                    format!("{e:#}"),
                )
                .await
                {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    /// What a device pushes its state as, after a command. The code under test
    /// takes DPs from whichever frame carries them, so only the fake uses it.
    const CMD_STATUS: u32 = 0x08;
    const KEY: &str = "0123456789abcdef";

    fn creds() -> Credentials {
        Credentials::new("bf9a8b7c6d5e4f3g2h1i", KEY).unwrap()
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    // ── Encryption ────────────────────────────────────────────────────────────

    #[test]
    fn encryption_matches_an_independent_implementation() {
        // From `openssl enc -aes-128-ecb -K <hex of KEY>`: the same bytes a
        // device would expect, computed by something other than this code.
        let got = encrypt(KEY.as_bytes().try_into().unwrap(), br#"{"dps":{"1":true}}"#);
        assert_eq!(
            got,
            hex("c27ee03f8be481e63320de7dc6eb429664215f365b0dad6b2ac8fab15b1d40bd")
        );
    }

    #[test]
    fn decryption_undoes_encryption_at_every_length() {
        let key: [u8; 16] = KEY.as_bytes().try_into().unwrap();
        // 16 is the case where padding is a whole extra block.
        for len in [0, 1, 15, 16, 17, 100] {
            let plain = vec![b'x'; len];
            assert_eq!(
                decrypt(&key, &encrypt(&key, &plain)).unwrap(),
                plain,
                "{len}"
            );
        }
    }

    #[test]
    fn a_wrong_key_says_the_key_is_wrong() {
        let right: [u8; 16] = KEY.as_bytes().try_into().unwrap();
        let wrong: [u8; 16] = *b"fedcba9876543210";
        let sealed = encrypt(&right, br#"{"dps":{"1":true},"t":1700000000}"#);
        let err = decrypt(&wrong, &sealed).unwrap_err();
        assert!(format!("{err:#}").contains("local key is wrong"), "{err:#}");
    }

    #[test]
    fn a_key_must_be_sixteen_characters() {
        assert!(Credentials::new("id", "short").is_err());
        assert!(Credentials::new("id", "0123456789abcdef0").is_err());
        assert!(Credentials::new("", KEY).is_err());
        assert!(Credentials::new("id", KEY).is_ok());
    }

    #[test]
    fn credentials_never_print_their_key() {
        assert!(!format!("{:?}", creds()).contains(KEY));
    }

    // ── Framing ───────────────────────────────────────────────────────────────

    #[test]
    fn a_heartbeat_captured_from_a_real_switch_decodes() {
        // What 172.16.255.12 answered to a heartbeat on 2026-11-28: return code
        // 0, no payload. Its CRC is the device's own, so this also checks ours.
        let wire = hex("000055aa00000000000000090000000c00000000b051ab030000aa55");
        let (frame, used) = decode_frame(&wire).unwrap().unwrap();
        assert_eq!(used, wire.len());
        assert_eq!(frame.cmd, 0x09);
        assert_eq!(frame.retcode, Some(0));
        assert!(frame.payload.is_empty());
    }

    #[test]
    fn a_frame_we_send_is_one_the_device_accepted() {
        // The DP query sent on 2026-11-28 with payload `{}`, which all three
        // switches answered rather than dropping as malformed.
        let ours = encode_frame(1, CMD_DP_QUERY, b"{}");
        assert_eq!(&ours[..16], &hex("000055aa000000010000000a0000000a")[..]);
        assert_eq!(&ours[ours.len() - 4..], &SUFFIX.to_be_bytes());
        // And it is well-formed by our own reader (it has no return code).
        let (frame, _) = decode_frame(&ours).unwrap().unwrap();
        assert_eq!(frame.payload, b"{}");
    }

    #[test]
    fn a_partial_frame_waits_for_the_rest() {
        let wire = hex("000055aa00000000000000090000000c00000000b051ab030000aa55");
        for cut in [0, 10, 16, wire.len() - 1] {
            assert!(decode_frame(&wire[..cut]).unwrap().is_none(), "{cut}");
        }
    }

    #[test]
    fn a_corrupted_frame_is_an_error() {
        let mut wire = hex("000055aa00000000000000090000000c00000000b051ab030000aa55");
        wire[19] = 1; // the return code, under the CRC
        assert!(decode_frame(&wire).is_err());
        assert!(decode_frame(&hex("deadbeef000000000000000900000000")).is_err());
    }

    #[test]
    fn a_frame_claiming_an_enormous_length_is_refused_before_it_is_buffered() {
        let mut wire = hex("000055aa0000000000000009");
        wire.extend_from_slice(&0x7fff_ffffu32.to_be_bytes());
        assert!(decode_frame(&wire).is_err());
    }

    #[test]
    fn two_frames_in_one_read_come_out_one_at_a_time() {
        let mut wire = encode_frame(1, CMD_CONTROL, &[0, 0, 0, 0]);
        wire.extend(encode_frame(2, CMD_STATUS, &[0, 0, 0, 0]));
        let (first, used) = decode_frame(&wire).unwrap().unwrap();
        assert_eq!(first.cmd, CMD_CONTROL);
        let (second, _) = decode_frame(&wire[used..]).unwrap().unwrap();
        assert_eq!(second.cmd, CMD_STATUS);
    }

    // ── Payloads ──────────────────────────────────────────────────────────────

    #[test]
    fn only_a_status_query_goes_without_the_version_header() {
        let c = creds();
        let query = command_payload(&c, CMD_DP_QUERY, &json!({}));
        assert!(!query.starts_with(b"3.3"));
        let control = command_payload(&c, CMD_CONTROL, &json!({}));
        assert!(control.starts_with(b"3.3"));
        assert_eq!(control.len(), 15 + 16);
    }

    #[test]
    fn a_pushed_state_is_read_through_its_version_header() {
        let c = creds();
        let mut payload = version_header().to_vec();
        payload.extend(encrypt(&c.local_key, br#"{"dps":{"1":false},"t":1}"#));
        assert_eq!(
            decode_payload(&c, &payload).unwrap(),
            Reply::Json(json!({"dps":{"1":false},"t":1}))
        );
    }

    #[test]
    fn a_device_error_is_read_as_text() {
        let c = creds();
        let sealed = encrypt(&c.local_key, b"json obj data unvalid");
        assert_eq!(
            decode_payload(&c, &sealed).unwrap(),
            Reply::Text("json obj data unvalid".into())
        );
    }

    #[test]
    fn a_metering_plug_reports_power_in_watts() {
        let dps = json!({"1": true, "18": 1234, "19": 2875, "20": 2301})
            .as_object()
            .unwrap()
            .clone();
        let r = Report::from_dps(dps).unwrap();
        assert!(r.relay);
        assert_eq!(r.power_w, Some(287.5));
        assert_eq!(r.voltage_v, Some(230.1));
        assert_eq!(r.current_a, Some(1.234));
    }

    #[test]
    fn a_plain_switch_reports_no_power_rather_than_zero() {
        let r = Report::from_dps(json!({"1": false, "9": 0}).as_object().unwrap().clone()).unwrap();
        assert!(!r.relay);
        assert_eq!(r.power_w, None);
    }

    #[test]
    fn a_state_without_a_relay_is_an_error() {
        assert!(Report::from_dps(json!({"19": 10}).as_object().unwrap().clone()).is_err());
    }

    #[test]
    fn dps_are_found_at_the_top_level_or_under_data() {
        assert!(dps_of(&json!({"dps": {"1": true}})).is_some());
        assert!(dps_of(&json!({"data": {"dps": {"1": true}}})).is_some());
        assert!(dps_of(&json!({"t": 1})).is_none());
    }

    // ── Against a device on a socket ──────────────────────────────────────────
    //
    // A real listener speaking the protocol from the device's side, as
    // `devices::read_capped`'s tests use real streams: what is under test is
    // the exchange, and the exchange is bytes on a socket.

    /// A frame as the device sends it: return code, then payload.
    fn device_frame(cmd: u32, retcode: u32, payload: &[u8]) -> Vec<u8> {
        let mut body = retcode.to_be_bytes().to_vec();
        body.extend_from_slice(payload);
        encode_frame(0, cmd, &body)
    }

    /// Reads one frame from the client and returns its decrypted JSON.
    async fn read_request(sock: &mut TcpStream, c: &Credentials) -> (u32, Value) {
        let mut buf = Vec::new();
        loop {
            if let Some((frame, _)) = decode_frame(&buf).unwrap() {
                let Reply::Json(json) = decode_payload(c, &frame.payload).unwrap() else {
                    panic!("request is not JSON");
                };
                return (frame.cmd, json);
            }
            let mut chunk = [0u8; 512];
            let n = sock.read(&mut chunk).await.unwrap();
            assert!(n > 0, "client hung up");
            buf.extend_from_slice(&chunk[..n]);
        }
    }

    /// A fake switch on localhost. `script` runs against each connection.
    async fn fake_switch<F, Fut>(script: F) -> (IpAddr, u16)
    where
        F: Fn(TcpStream) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                script(sock).await;
            }
        });
        (addr.ip(), addr.port())
    }

    #[tokio::test]
    async fn a_status_query_returns_the_switch_state() {
        let (ip, port) = fake_switch(|mut sock| async move {
            let c = creds();
            let (cmd, json) = read_request(&mut sock, &c).await;
            assert_eq!(cmd, CMD_DP_QUERY);
            assert_eq!(json["devId"], c.device_id);
            let state = encrypt(&c.local_key, br#"{"devId":"x","dps":{"1":true,"19":605}}"#);
            sock.write_all(&device_frame(CMD_DP_QUERY, 0, &state))
                .await
                .unwrap();
        })
        .await;

        let r = fetch_report(ip, port, &creds()).await.unwrap();
        assert!(r.relay);
        assert_eq!(r.power_w, Some(60.5));
    }

    #[tokio::test]
    async fn firmware_that_refuses_the_status_query_is_asked_the_other_way() {
        let (ip, port) = fake_switch(|mut sock| async move {
            let c = creds();
            let (cmd, _) = read_request(&mut sock, &c).await;
            assert_eq!(cmd, CMD_DP_QUERY);
            let refusal = encrypt(&c.local_key, b"json obj data unvalid");
            sock.write_all(&device_frame(CMD_DP_QUERY, 1, &refusal))
                .await
                .unwrap();

            let (cmd, json) = read_request(&mut sock, &c).await;
            assert_eq!(cmd, CMD_CONTROL_NEW);
            assert!(json["dps"]["1"].is_null(), "names the DPs it wants: {json}");
            let mut state = version_header().to_vec();
            state.extend(encrypt(&c.local_key, br#"{"dps":{"1":false}}"#));
            sock.write_all(&device_frame(CMD_STATUS, 0, &state))
                .await
                .unwrap();
        })
        .await;

        let r = fetch_report(ip, port, &creds()).await.unwrap();
        assert!(!r.relay);
    }

    #[tokio::test]
    async fn a_relay_command_waits_past_the_acknowledgement_for_the_new_state() {
        let (ip, port) = fake_switch(|mut sock| async move {
            let c = creds();
            let (cmd, json) = read_request(&mut sock, &c).await;
            assert_eq!(cmd, CMD_CONTROL);
            assert_eq!(json["dps"]["1"], true);
            // The acknowledgement: nothing in it.
            sock.write_all(&device_frame(CMD_CONTROL, 0, &[]))
                .await
                .unwrap();
            let mut state = version_header().to_vec();
            state.extend(encrypt(&c.local_key, br#"{"dps":{"1":true}}"#));
            sock.write_all(&device_frame(CMD_STATUS, 0, &state))
                .await
                .unwrap();
        })
        .await;

        set_relay(ip, port, &creds(), true).await.unwrap();
    }

    #[tokio::test]
    async fn a_relay_command_the_device_only_acknowledges_is_not_a_success() {
        // The `mystrom_switch::set_relay` rule: a timer is marked done on `Ok`,
        // so silence after the ack must not read as the switch having switched.
        let (ip, port) = fake_switch(|mut sock| async move {
            let c = creds();
            let _ = read_request(&mut sock, &c).await;
            sock.write_all(&device_frame(CMD_CONTROL, 0, &[]))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(10)).await;
        })
        .await;

        assert!(set_relay(ip, port, &creds(), true).await.is_err());
    }

    #[tokio::test]
    async fn a_refused_relay_command_is_an_error() {
        let (ip, port) = fake_switch(|mut sock| async move {
            let c = creds();
            let _ = read_request(&mut sock, &c).await;
            sock.write_all(&device_frame(CMD_CONTROL, 2, &[]))
                .await
                .unwrap();
        })
        .await;

        let err = set_relay(ip, port, &creds(), false).await.unwrap_err();
        assert!(format!("{err:#}").contains("refused"), "{err:#}");
    }

    // ── The keys file ─────────────────────────────────────────────────────────

    /// What `tinytuya wizard` writes, trimmed to two devices and with extra
    /// fields of the kind it includes.
    const WIZARD_OUTPUT: &str = r#"[
        {"name": "Hall light", "id": "bf11111111111111111111", "key": "0123456789abcdef",
         "mac": "d8:1f:12:3c:63:3f", "category": "kg", "product_name": "Smart Switch",
         "uuid": "abc", "sub": false, "icon": "https://example.invalid/i.png"},
        {"name": "No MAC", "id": "bf22222222222222222222", "key": "fedcba9876543210",
         "ip": "172.16.255.13", "version": "3.3"},
        {"name": "Broken", "id": "", "key": ""}
    ]"#;

    #[test]
    fn the_wizards_file_parses_and_unusable_entries_are_dropped() {
        let entries = parse_keys_file(WIZARD_OUTPUT).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name.as_deref(), Some("Hall light"));
    }

    #[test]
    fn an_entry_is_matched_by_mac_before_address() {
        let entries = parse_keys_file(WIZARD_OUTPUT).unwrap();
        let here: IpAddr = "172.16.255.12".parse().unwrap();
        let elsewhere: IpAddr = "172.16.255.99".parse().unwrap();
        // Arp's spelling of the same MAC, at a new address.
        let found = entry_for(&entries, elsewhere, Some("D8:1F:12:3C:63:3F")).unwrap();
        assert_eq!(found.id, "bf11111111111111111111");
        // An entry with a MAC is never matched by address alone.
        assert!(entry_for(&entries, here, None).is_none());
        // An entry without one is.
        let by_ip = entry_for(
            &entries,
            "172.16.255.13".parse().unwrap(),
            Some("AA:BB:CC:00:00:01"),
        );
        assert_eq!(by_ip.unwrap().id, "bf22222222222222222222");
    }

    async fn pool_with_switch(ip: IpAddr) -> SqlitePool {
        let pool = crate::db::init("sqlite://:memory:").await.unwrap();
        save_device(&pool, ip, NAME, Some("D8:1F:12:3C:63:3F"))
            .await
            .unwrap();
        pool
    }

    #[tokio::test]
    async fn keys_are_stored_once_and_a_changed_key_replaces_them() {
        let ip: IpAddr = "172.16.255.12".parse().unwrap();
        let pool = pool_with_switch(ip).await;
        let mac = Some("D8:1F:12:3C:63:3F");
        assert!(load_all(&pool).await.unwrap()[0].credentials.is_none());

        let entries = parse_keys_file(WIZARD_OUTPUT).unwrap();
        assert!(apply_keys(&pool, ip, mac, &entries).await.unwrap());
        assert!(
            !apply_keys(&pool, ip, mac, &entries).await.unwrap(),
            "a file left in place is not a fresh import every cycle"
        );
        let stored = load_all(&pool).await.unwrap()[0]
            .credentials
            .clone()
            .unwrap();
        assert_eq!(stored.device_id, "bf11111111111111111111");
        assert_eq!(stored.local_key(), "0123456789abcdef");

        // Re-paired: same device, new key.
        let mut repaired = entries.clone();
        repaired[0].key = "aaaaaaaaaaaaaaaa".into();
        assert!(apply_keys(&pool, ip, mac, &repaired).await.unwrap());
        let id = load_all(&pool).await.unwrap()[0].id;
        assert_eq!(
            load_credentials(&pool, id)
                .await
                .unwrap()
                .unwrap()
                .local_key(),
            "aaaaaaaaaaaaaaaa"
        );
    }

    #[tokio::test]
    async fn a_key_of_the_wrong_length_is_not_stored() {
        let ip: IpAddr = "172.16.255.12".parse().unwrap();
        let pool = pool_with_switch(ip).await;
        let mut entries = parse_keys_file(WIZARD_OUTPUT).unwrap();
        entries[0].key = "too short".into();
        assert!(
            !apply_keys(&pool, ip, Some("D8:1F:12:3C:63:3F"), &entries)
                .await
                .unwrap()
        );
        assert!(load_all(&pool).await.unwrap()[0].credentials.is_none());
    }

    // ── Detection and storage ─────────────────────────────────────────────────

    fn fp(ports: Vec<u16>) -> Fingerprint {
        Fingerprint {
            ip: "172.16.255.12".parse().unwrap(),
            open_ports: ports,
            http: vec![],
        }
    }

    #[test]
    fn detect_wants_6668_and_no_web_server() {
        assert!(detect(&fp(vec![6668])));
        assert!(!detect(&fp(vec![80, 6668])));
        assert!(!detect(&fp(vec![80])));
        assert!(!detect(&fp(vec![])));
    }

    #[tokio::test]
    async fn a_switch_that_does_not_meter_writes_nothing() {
        let ip: IpAddr = "172.16.255.12".parse().unwrap();
        let pool = pool_with_switch(ip).await;
        let id = load_all(&pool).await.unwrap()[0].id;
        let t0 = DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap();
        write_poll(&pool, id, None, None, t0, 5).await.unwrap();
        let raw: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM RawDeviceMeasurements")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(raw, 0);
    }

    #[tokio::test]
    async fn a_metering_switch_integrates_like_any_other_but_not_across_a_gap() {
        let ip: IpAddr = "172.16.255.12".parse().unwrap();
        let pool = pool_with_switch(ip).await;
        let id = load_all(&pool).await.unwrap()[0].id;
        let t0 = DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap();
        let t1 = t0 + chrono::Duration::seconds(5);
        write_poll(&pool, id, Some(100.0), Some((100.0, t0)), t1, 5)
            .await
            .unwrap();
        let t2 = t1 + chrono::Duration::hours(2);
        write_poll(&pool, id, Some(100.0), Some((100.0, t1)), t2, 5)
            .await
            .unwrap();
        let energy: Vec<f64> = sqlx::query_scalar("SELECT energy_ws FROM Energy ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
        // 100 W for 5 s, and nothing invented for the two hours after.
        assert_eq!(energy, vec![500.0]);
    }
}
