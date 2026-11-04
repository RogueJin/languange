//! Passkey (WebAuthn) auth, modelled on companyos: device biometrics log in,
//! nothing to type or remember. The server stores only credential public
//! keys; a one-time setup code (printed on first serve start) gates
//! registration of new devices.
use anyhow::{anyhow, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;
use webauthn_rs::prelude::*;
use webauthn_rs_proto::ResidentKeyRequirement;

const SESSION_TTL: i64 = 30 * 24 * 3600;
const CHALLENGE_TTL: i64 = 300;

pub struct Auth {
    /// One Webauthn instance per allowed origin (LAN domain, tailnet domain...).
    by_host: HashMap<String, Webauthn>,
    default_host: String,
    dir: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PasskeyEntry {
    pub id: String,
    pub name: String,
    pub credential: Passkey,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub name: String,
    pub cred_id: String,
    pub expires: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Challenge {
    kind: String,
    binding_hash: String,
    body: Value,
    expires: i64,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn hash(s: &str) -> String {
    Sha256::digest(s.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn token() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

fn invalid(msg: &str) -> anyhow::Error {
    anyhow!("{msg}")
}

impl Auth {
    pub fn new(dir: PathBuf, origins: &[String]) -> Result<Self> {
        let mut by_host = HashMap::new();
        let mut default_host = String::new();
        for origin in origins {
            let url = url::Url::parse(origin).context("rp_origins 必须是合法 URL")?;
            let host = url
                .host_str()
                .ok_or_else(|| anyhow!("rp_origins 缺少主机名"))?
                .to_string();
            let webauthn = WebauthnBuilder::new(&host, &url)?
                .rp_name("News Drill")
                .build()?;
            if default_host.is_empty() {
                default_host = host.clone();
            }
            by_host.insert(host, webauthn);
        }
        if by_host.is_empty() {
            return Err(anyhow!("rp_origins 不能为空"));
        }
        fs::create_dir_all(&dir)?;
        Ok(Self {
            by_host,
            default_host,
            dir,
        })
    }

    /// Webauthn instance for the request's Host header.
    fn wa(&self, host: &str) -> &Webauthn {
        let host = host.split(':').next().unwrap_or(host);
        self.by_host.get(host).unwrap_or(&self.by_host[&self.default_host])
    }

    // ---------- persistence ----------

    fn read<T: DeserializeOwned + Default>(&self, name: &str) -> T {
        let path = self.dir.join(name);
        fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    fn write<T: Serialize>(&self, name: &str, v: &T) -> Result<()> {
        fs::write(self.dir.join(name), serde_json::to_string_pretty(v)?)?;
        Ok(())
    }

    pub fn passkeys(&self) -> Vec<PasskeyEntry> {
        self.read("passkeys.json")
    }

    fn save_passkeys(&self, keys: &[PasskeyEntry]) -> Result<()> {
        self.write("passkeys.json", &keys)
    }

    fn sessions(&self) -> HashMap<String, Session> {
        let all: HashMap<String, Session> = self.read("sessions.json");
        all.into_iter()
            .filter(|(_, s)| s.expires > now())
            .collect()
    }

    fn save_sessions(&self, sessions: &HashMap<String, Session>) -> Result<()> {
        self.write("sessions.json", sessions)
    }

    fn challenges(&self) -> HashMap<String, Challenge> {
        let all: HashMap<String, Challenge> = self.read("challenges.json");
        all.into_iter()
            .filter(|(_, c)| c.expires > now())
            .collect()
    }

    fn save_challenges(&self, challenges: &HashMap<String, Challenge>) -> Result<()> {
        self.write("challenges.json", challenges)
    }

    /// One-time registration code. Generated on first run; the operator reads
    /// it from the server terminal or data/auth/setup-code (mode 0600).
    pub fn setup_code(&self) -> Result<String> {
        let path = self.dir.join("setup-code");
        if let Ok(code) = fs::read_to_string(&path) {
            return Ok(code.trim().to_string());
        }
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let code = token()[..16].to_string();
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        f.write_all(code.as_bytes())?;
        Ok(code)
    }

    // ---------- registration ----------

    pub fn register_options(&self, host: &str, code: &str, name: &str) -> Result<(Value, String)> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 30 {
            return Err(invalid("名字为空或太长（1-30 字符）"));
        }
        if hash(code.trim()) != hash(&self.setup_code()?) {
            return Err(invalid("注册码不对，去服务器终端看"));
        }
        let keys = self.passkeys();
        if keys.len() >= 20 {
            return Err(invalid("设备数量已达上限"));
        }
        let excluded = keys
            .iter()
            .map(|k| k.credential.cred_id().clone())
            .collect::<Vec<_>>();
        let user_uuid = Uuid::new_v4();
        let (mut options, state) = self
            .wa(host)
            .start_passkey_registration(user_uuid, name, name, Some(excluded))
            .map_err(|e| invalid(&format!("registration options: {e}")))?;
        // Resident (discoverable) credential: Face ID without typing a username.
        if let Some(sel) = options.public_key.authenticator_selection.as_mut() {
            sel.resident_key = Some(ResidentKeyRequirement::Required);
            sel.require_resident_key = true;
        }
        let cid = token();
        let binding = token();
        let mut challenges = self.challenges();
        challenges.insert(
            hash(&cid),
            Challenge {
                kind: "reg".into(),
                binding_hash: hash(&binding),
                body: json!({"state": state, "name": name}),
                expires: now() + CHALLENGE_TTL,
            },
        );
        self.save_challenges(&challenges)?;
        Ok((json!({"id": cid, "options": options}), binding))
    }

    pub fn register_finish(&self, host: &str, cid: &str, binding: &str, credential: Value) -> Result<(String, String)> {
        let body = self.consume(cid, binding, "reg")?;
        let state: PasskeyRegistration =
            serde_json::from_value(body["state"].clone()).map_err(|e| invalid(&e.to_string()))?;
        let reg: RegisterPublicKeyCredential =
            serde_json::from_value(credential).map_err(|e| invalid(&e.to_string()))?;
        let passkey = self
            .wa(host)
            .finish_passkey_registration(&reg, &state)
            .map_err(|e| invalid(&format!("密钥验证失败: {e}")))?;
        let mut keys = self.passkeys();
        let entry = PasskeyEntry {
            id: URL_SAFE_NO_PAD.encode(passkey.cred_id().as_slice()),
            name: body["name"].as_str().unwrap_or("device").to_string(),
            credential: passkey,
            created_at: now(),
        };
        let name = entry.name.clone();
        keys.retain(|k| k.id != entry.id);
        keys.push(entry);
        self.save_passkeys(&keys)?;
        Ok((self.create_session(&name, "")?, name))
    }

    // ---------- login ----------

    pub fn login_options(&self, host: &str) -> Result<(Value, String)> {
        let keys = self.passkeys();
        if keys.is_empty() {
            return Err(invalid("还没有注册的设备，先注册"));
        }
        let creds: Vec<Passkey> = keys.iter().map(|k| k.credential.clone()).collect();
        let (options, state) = self
            .wa(host)
            .start_passkey_authentication(&creds)
            .map_err(|e| invalid(&format!("login options: {e}")))?;
        let cid = token();
        let binding = token();
        let mut challenges = self.challenges();
        challenges.insert(
            hash(&cid),
            Challenge {
                kind: "login".into(),
                binding_hash: hash(&binding),
                body: json!(state),
                expires: now() + CHALLENGE_TTL,
            },
        );
        self.save_challenges(&challenges)?;
        Ok((json!({"id": cid, "options": options}), binding))
    }

    pub fn login_finish(&self, host: &str, cid: &str, binding: &str, credential: Value) -> Result<(String, String)> {
        let body = self.consume(cid, binding, "login")?;
        let state: PasskeyAuthentication =
            serde_json::from_value(body).map_err(|e| invalid(&e.to_string()))?;
        let reg: PublicKeyCredential =
            serde_json::from_value(credential).map_err(|e| invalid(&e.to_string()))?;
        let result = self
            .wa(host)
            .finish_passkey_authentication(&reg, &state)
            .map_err(|e| invalid(&format!("密钥验证失败: {e}")))?;
        let cred_id = URL_SAFE_NO_PAD.encode(result.cred_id().as_slice());
        let mut keys = self.passkeys();
        let Some(entry) = keys.iter_mut().find(|k| k.id == cred_id) else {
            return Err(invalid("这把密钥没有注册过"));
        };
        entry.credential.update_credential(&result);
        let name = entry.name.clone();
        self.save_passkeys(&keys)?;
        Ok((self.create_session(&name, &cred_id)?, name))
    }

    // ---------- sessions ----------

    fn create_session(&self, name: &str, cred_id: &str) -> Result<String> {
        let tok = token();
        let mut sessions = self.sessions();
        sessions.insert(
            hash(&tok),
            Session {
                name: name.to_string(),
                cred_id: cred_id.to_string(),
                expires: now() + SESSION_TTL,
            },
        );
        self.save_sessions(&sessions)?;
        Ok(tok)
    }

    pub fn session(&self, tok: &str) -> Option<Session> {
        if tok.is_empty() || tok.len() > 200 {
            return None;
        }
        self.sessions().get(&hash(tok)).cloned()
    }

    pub fn logout(&self, tok: &str) -> Result<()> {
        let mut sessions = self.sessions();
        sessions.remove(&hash(tok));
        self.save_sessions(&sessions)
    }

    // ---------- challenge helpers ----------

    fn consume(&self, cid: &str, binding: &str, kind: &str) -> Result<Value> {
        let mut challenges = self.challenges();
        let Some(c) = challenges.remove(&hash(cid)) else {
            return Err(invalid("验证会话已过期，请重试"));
        };
        self.save_challenges(&challenges)?;
        if c.kind != kind || c.binding_hash != hash(binding) {
            return Err(invalid("验证会话不匹配，请重试"));
        }
        Ok(c.body)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn token_lengths() {
        assert_eq!(super::token().len(), 64);
        assert_eq!(super::hash("x").len(), 64);
    }
}
