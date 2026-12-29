//! Permission Token System - Encrypted shareable links with role-based access
//!
//! Uses ChaCha20-Poly1305 (via `ring`) for authenticated encryption of
//! permission tokens: tampering with a token makes decryption fail.
//! Session ids, keys and nonces come from the OS CSPRNG (`ring::rand`).

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

/// Permission roles for sync sessions
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[repr(u8)]
pub enum SyncRole {
    Viewer = 0,    // Read-only access
    Commenter = 1, // Can add comments/annotations
    Editor = 2,    // Full edit access
}

impl SyncRole {
    pub fn can_edit(&self) -> bool {
        matches!(self, SyncRole::Editor)
    }

    pub fn can_comment(&self) -> bool {
        matches!(self, SyncRole::Commenter | SyncRole::Editor)
    }
}

/// Permission token payload
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionToken {
    pub session_id: String,
    pub role: SyncRole,
    pub created_at: u64,
    pub expires_at: Option<u64>,
    pub creator_id: String,
}

/// Session info for sync
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncSession {
    pub id: String,
    pub name: String,
    pub secret_key: String, // Base64 encoded 32-byte key
    pub created_at: u64,
    pub host_id: String,
}

/// Fill `buf` from the operating system CSPRNG.
fn fill_random(buf: &mut [u8]) -> Result<(), String> {
    use ring::rand::{SecureRandom, SystemRandom};
    SystemRandom::new()
        .fill(buf)
        .map_err(|_| "Failed to obtain secure random bytes".to_string())
}

/// Generate a random session ID (64 bits from the OS CSPRNG, hex encoded)
fn generate_id() -> Result<String, String> {
    let mut bytes = [0u8; 8];
    fill_random(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{:02x}", b)).collect())
}

/// Generate a 32-byte random key from the OS CSPRNG
fn generate_key() -> Result<[u8; 32], String> {
    let mut key = [0u8; 32];
    fill_random(&mut key)?;
    Ok(key)
}

/// Authenticated encryption with ChaCha20-Poly1305.
/// Output layout: 12-byte random nonce || ciphertext || 16-byte Poly1305 tag.
fn encrypt_token(data: &[u8], key: &[u8; 32]) -> Result<Vec<u8>, String> {
    use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};

    let mut nonce = [0u8; 12];
    fill_random(&mut nonce)?;

    let unbound = UnboundKey::new(&CHACHA20_POLY1305, key)
        .map_err(|_| "Invalid encryption key".to_string())?;
    let sealing_key = LessSafeKey::new(unbound);

    let mut in_out = data.to_vec();
    sealing_key
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::empty(),
            &mut in_out,
        )
        .map_err(|_| "Encryption failed".to_string())?;

    let mut encrypted = Vec::with_capacity(12 + in_out.len());
    encrypted.extend_from_slice(&nonce);
    encrypted.extend_from_slice(&in_out);
    Ok(encrypted)
}

/// Decrypt and authenticate a token. Returns `None` if the ciphertext or
/// tag was tampered with, or the key is wrong.
fn decrypt_token(encrypted: &[u8], key: &[u8; 32]) -> Option<Vec<u8>> {
    use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};

    // nonce (12) + at least the Poly1305 tag (16)
    if encrypted.len() < 12 + CHACHA20_POLY1305.tag_len() {
        return None;
    }
    let nonce: [u8; 12] = encrypted[..12].try_into().ok()?;
    let unbound = UnboundKey::new(&CHACHA20_POLY1305, key).ok()?;
    let opening_key = LessSafeKey::new(unbound);

    let mut in_out = encrypted[12..].to_vec();
    let plaintext = opening_key
        .open_in_place(Nonce::assume_unique_for_key(nonce), Aad::empty(), &mut in_out)
        .ok()?;
    Some(plaintext.to_vec())
}

/// Create a new sync session
#[tauri::command]
pub fn create_sync_session(name: String) -> Result<SyncSession, String> {
    let key = generate_key()?;
    let session = SyncSession {
        id: generate_id()?,
        name,
        secret_key: URL_SAFE_NO_PAD.encode(key),
        created_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        host_id: generate_id()?,
    };
    Ok(session)
}

/// Generate an encrypted permission link
#[tauri::command]
pub fn generate_permission_link(
    session: SyncSession,
    role: SyncRole,
    expires_hours: Option<u64>,
) -> Result<String, String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let token = PermissionToken {
        session_id: session.id.clone(),
        role,
        created_at: now,
        expires_at: expires_hours
            .map(|h| {
                h.checked_mul(3600)
                    .and_then(|secs| now.checked_add(secs))
                    .ok_or_else(|| "Expiry is out of range".to_string())
            })
            .transpose()?,
        creator_id: session.host_id.clone(),
    };

    let key: [u8; 32] = URL_SAFE_NO_PAD
        .decode(&session.secret_key)
        .map_err(|e| e.to_string())?
        .try_into()
        .map_err(|_| "Invalid key length")?;

    let json = serde_json::to_vec(&token).map_err(|e| e.to_string())?;
    let encrypted = encrypt_token(&json, &key)?;
    let encoded = URL_SAFE_NO_PAD.encode(&encrypted);

    // Format: rook://sync/{session_id}/{encrypted_token}
    Ok(format!("rook://sync/{}/{}", session.id, encoded))
}

/// Parse and validate a permission link
#[tauri::command]
pub fn parse_permission_link(link: String, secret_key: String) -> Result<PermissionToken, String> {
    // Parse link format: rook://sync/{session_id}/{encrypted_token}
    let rest = link
        .strip_prefix("rook://sync/")
        .ok_or_else(|| "Invalid link format: missing rook://sync/ prefix".to_string())?;
    let parts: Vec<&str> = rest.split('/').collect();
    if parts.len() != 2 || parts[0].is_empty() || parts[1].is_empty() {
        return Err("Invalid link format".to_string());
    }

    let encrypted = URL_SAFE_NO_PAD
        .decode(parts[1])
        .map_err(|e| format!("Decode error: {}", e))?;

    let key: [u8; 32] = URL_SAFE_NO_PAD
        .decode(&secret_key)
        .map_err(|e| e.to_string())?
        .try_into()
        .map_err(|_| "Invalid key length")?;

    let decrypted = decrypt_token(&encrypted, &key).ok_or("Decryption failed")?;
    let token: PermissionToken =
        serde_json::from_slice(&decrypted).map_err(|e| format!("Parse error: {}", e))?;

    // Validate expiration
    if let Some(expires) = token.expires_at {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if now > expires {
            return Err("Token expired".to_string());
        }
    }

    // Validate session ID matches
    if token.session_id != parts[0] {
        return Err("Session ID mismatch".to_string());
    }

    Ok(token)
}

/// Validate if a role can perform an action
#[tauri::command]
pub fn validate_permission(role: SyncRole, action: String) -> bool {
    match action.as_str() {
        "view" => true,
        "comment" => role.can_comment(),
        "edit" => role.can_edit(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_create_session() {
        let session = create_sync_session("Test Session".to_string()).unwrap();
        assert!(!session.id.is_empty());
        assert_eq!(session.name, "Test Session");
        assert!(!session.secret_key.is_empty());
    }

    #[test]
    fn test_permission_link_roundtrip() {
        let session = create_sync_session("Test".to_string()).unwrap();
        let link = generate_permission_link(session.clone(), SyncRole::Editor, None).unwrap();
        
        assert!(link.starts_with("rook://sync/"));
        
        let token = parse_permission_link(link, session.secret_key).unwrap();
        assert_eq!(token.role, SyncRole::Editor);
        assert_eq!(token.session_id, session.id);
    }

    #[test]
    fn test_tampered_token_is_rejected() {
        let session = create_sync_session("Test".to_string()).unwrap();
        let link = generate_permission_link(session.clone(), SyncRole::Viewer, None).unwrap();
        // Flip a character well inside the encoded token (not the final
        // character, whose low bits may be base64 padding).
        let mut tampered: Vec<char> = link.chars().collect();
        let idx = tampered.len() - 10;
        tampered[idx] = if tampered[idx] == 'A' { 'B' } else { 'A' };
        let tampered: String = tampered.into_iter().collect();
        assert!(parse_permission_link(tampered, session.secret_key.clone()).is_err());
        // Wrong key must also fail authentication.
        let other = create_sync_session("Other".to_string()).unwrap();
        assert!(parse_permission_link(link, other.secret_key).is_err());
    }

    #[test]
    fn test_link_without_prefix_is_rejected() {
        let session = create_sync_session("Test".to_string()).unwrap();
        let link = generate_permission_link(session.clone(), SyncRole::Viewer, None).unwrap();
        let stripped = link.strip_prefix("rook://sync/").unwrap().to_string();
        assert!(parse_permission_link(stripped, session.secret_key).is_err());
    }

    #[test]
    fn test_expiry_overflow_is_rejected() {
        let session = create_sync_session("Test".to_string()).unwrap();
        assert!(
            generate_permission_link(session, SyncRole::Viewer, Some(u64::MAX)).is_err()
        );
    }

    #[test]
    fn test_role_permissions() {
        assert!(!SyncRole::Viewer.can_edit());
        assert!(!SyncRole::Viewer.can_comment());
        
        assert!(!SyncRole::Commenter.can_edit());
        assert!(SyncRole::Commenter.can_comment());
        
        assert!(SyncRole::Editor.can_edit());
        assert!(SyncRole::Editor.can_comment());
    }
}
