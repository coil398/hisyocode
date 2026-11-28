use std::collections::HashMap;
use std::fmt;

use chacha20poly1305::aead::generic_array::GenericArray;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::ChaCha20Poly1305;
use hkdf::Hkdf;
use sha2::Sha256;
use x25519_dalek::{ReusableSecret, StaticSecret};
use zeroize::Zeroizing;

use crate::pairing::PairingCode;

pub use x25519_dalek::PublicKey;

const INFO_PREFIX: &[u8] = b"hisyocode-e2e v2";
const INFO_C2S: &[u8] = b" c2s";
const INFO_S2C: &[u8] = b" s2c";
const HELLO_TAG: u8 = 0x10;
const HELLO_LEN: usize = 66;
const MODE_PAIR: u8 = 0;
const MODE_RECONNECT: u8 = 1;

/// Fixed protocol failures. `as_str` never includes key material or plaintext.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum E2eError {
    WrongDirection,
    Replay,
    OutOfOrder,
    Tampered,
    Malformed,
    Exhausted,
    PinMismatch,
}

impl E2eError {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WrongDirection => "wrong direction",
            Self::Replay => "replay",
            Self::OutOfOrder => "out of order",
            Self::Tampered => "tampered",
            Self::Malformed => "malformed",
            Self::Exhausted => "exhausted",
            Self::PinMismatch => "pin mismatch",
        }
    }
}

impl fmt::Display for E2eError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Environment,
    Client,
}

impl Role {
    fn send_dir(self) -> Direction {
        match self {
            Self::Client => Direction::C2s,
            Self::Environment => Direction::S2c,
        }
    }

    fn recv_dir(self) -> Direction {
        match self {
            Self::Client => Direction::S2c,
            Self::Environment => Direction::C2s,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Direction {
    C2s = 1,
    S2c = 2,
}

impl Direction {
    fn from_byte(byte: u8) -> Result<Self, E2eError> {
        match byte {
            1 => Ok(Self::C2s),
            2 => Ok(Self::S2c),
            _ => Err(E2eError::Malformed),
        }
    }

    fn tag(self) -> [u8; 4] {
        u32::from(self as u8).to_be_bytes()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Frame {
    pub dir: Direction,
    pub counter: u64,
    pub ciphertext: Vec<u8>,
}

impl fmt::Debug for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Frame(dir={:?}, counter={}, ct_len={})",
            self.dir,
            self.counter,
            self.ciphertext.len()
        )
    }
}

impl Frame {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(9 + self.ciphertext.len());
        out.push(self.dir as u8);
        out.extend_from_slice(&self.counter.to_be_bytes());
        out.extend_from_slice(&self.ciphertext);
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, E2eError> {
        if bytes.len() < 9 {
            return Err(E2eError::Malformed);
        }
        let dir = Direction::from_byte(bytes[0])?;
        let mut counter_bytes = [0u8; 8];
        counter_bytes.copy_from_slice(&bytes[1..9]);
        Ok(Self {
            dir,
            counter: u64::from_be_bytes(counter_bytes),
            ciphertext: bytes[9..].to_vec(),
        })
    }
}

/// Long-term X25519 key. `Debug` is a fixed label.
pub struct Identity {
    secret: StaticSecret,
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Identity")
    }
}

impl Identity {
    pub fn new() -> Self {
        Self {
            secret: StaticSecret::random(),
        }
    }

    pub fn public(&self) -> PublicKey {
        PublicKey::from(&self.secret)
    }

    /// Load the long-term key from `<base>/.hisyocode/e2e/identity`, or create that file.
    ///
    /// The file is 32 raw bytes. Any other length is an error and the file is left unchanged.
    /// The write goes to a temporary file in the same directory, then renames into place.
    /// Unix creates the file as mode 0600 and the `.hisyocode` and `.hisyocode/e2e` directories as mode 0700.
    /// On Windows, mode 0600 is a no-op. The per-user profile ACL is the protection.
    pub fn load_or_create(base: &std::path::Path) -> std::io::Result<Self> {
        let path = disk::identity_path(base);
        if let Some(bytes) = disk::read_key_file(&path)? {
            return Ok(Self::from_key(bytes));
        }
        let created = Self::new();
        let secret = Zeroizing::new(created.secret.to_bytes());
        let dir = disk::e2e_root(base)?;
        match disk::write_new_file(&dir, "identity", secret.as_slice()) {
            Ok(()) => Ok(created),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                match disk::read_key_file(&path)? {
                    Some(bytes) => Ok(Self::from_key(bytes)),
                    None => Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "identity missing",
                    )),
                }
            }
            Err(err) => Err(err),
        }
    }

    fn from_key(bytes: Zeroizing<[u8; 32]>) -> Self {
        Self {
            secret: StaticSecret::from(*bytes),
        }
    }
}

/// Directory layout and atomic writes for long-term key files.
mod disk {
    use std::io::{Read, Write};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use zeroize::Zeroizing;

    pub(super) fn identity_path(base: &Path) -> PathBuf {
        base.join(".hisyocode").join("e2e").join("identity")
    }

    pub(super) fn e2e_root(base: &Path) -> std::io::Result<PathBuf> {
        let hisyocode = base.join(".hisyocode");
        ensure_dir(&hisyocode)?;
        let e2e = hisyocode.join("e2e");
        ensure_dir(&e2e)?;
        Ok(e2e)
    }

    pub(super) fn pins_dir(base: &Path) -> std::io::Result<PathBuf> {
        let pins = e2e_root(base)?.join("pins");
        ensure_dir(&pins)?;
        Ok(pins)
    }

    /// `<base>/.hisyocode/e2e/pins/<room-hex>`. Does not create directories.
    pub(super) fn pin_path(base: &Path, room: &[u8]) -> Option<PathBuf> {
        let name = room_name(room)?;
        Some(base.join(".hisyocode").join("e2e").join("pins").join(name))
    }

    pub(super) fn room_name(room: &[u8]) -> Option<String> {
        if room.is_empty() {
            return None;
        }
        Some(hex(room))
    }

    fn hex(bytes: &[u8]) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
        out
    }

    pub(super) fn read_key_file(path: &Path) -> std::io::Result<Option<Zeroizing<[u8; 32]>>> {
        let mut file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        let mut raw = Zeroizing::new([0u8; 33]);
        let mut filled = 0;
        while filled < raw.len() {
            match file.read(&mut raw[filled..])? {
                0 => break,
                n => filled += n,
            }
        }
        if filled != 32 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "key length",
            ));
        }
        let mut key = Zeroizing::new([0u8; 32]);
        key.copy_from_slice(&raw[..32]);
        Ok(Some(key))
    }

    pub(super) fn write_new_file(dir: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
        write_atomic(dir, name, bytes, false)
    }

    pub(super) fn write_replacing(dir: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
        write_atomic(dir, name, bytes, true)
    }

    fn write_atomic(dir: &Path, name: &str, bytes: &[u8], replace: bool) -> std::io::Result<()> {
        ensure_dir(dir)?;
        let dest = dir.join(name);
        let tmp = temp_path(dir, name);
        let result = (|| {
            let mut file = open_private(&tmp)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            drop(file);
            if replace {
                publish_replace(&tmp, &dest)
            } else {
                publish_new(&tmp, &dest)
            }
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    fn ensure_dir(path: &Path) -> std::io::Result<()> {
        match create_dir_private(path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists && path.is_dir() => {}
            Err(err) => return Err(err),
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }

    fn create_dir_private(path: &Path) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            return std::fs::DirBuilder::new().mode(0o700).create(path);
        }
        #[cfg(not(unix))]
        {
            std::fs::create_dir(path)
        }
    }

    fn open_private(path: &Path) -> std::io::Result<std::fs::File> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(file)
    }

    fn publish_new(tmp: &Path, dest: &Path) -> std::io::Result<()> {
        if dest.exists() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "key exists",
            ));
        }
        std::fs::rename(tmp, dest)
    }

    #[cfg(unix)]
    fn publish_replace(tmp: &Path, dest: &Path) -> std::io::Result<()> {
        std::fs::rename(tmp, dest)
    }

    /// Windows `rename` does not replace an existing file. Remove then rename.
    #[cfg(not(unix))]
    fn publish_replace(tmp: &Path, dest: &Path) -> std::io::Result<()> {
        if dest.exists() {
            std::fs::remove_file(dest)?;
        }
        std::fs::rename(tmp, dest)
    }

    fn temp_path(dir: &Path, name: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        dir.join(format!(".{name}.{}.{n}.tmp", std::process::id()))
    }
}

/// How this handshake mixes the pairing code. Reconnect has no code.
#[derive(Clone, Copy)]
pub enum PairMode<'a> {
    Pair(&'a PairingCode),
    Reconnect,
}

impl<'a> PairMode<'a> {
    fn byte(self) -> u8 {
        match self {
            Self::Pair(_) => MODE_PAIR,
            Self::Reconnect => MODE_RECONNECT,
        }
    }

    fn code(self) -> &'a [u8] {
        match self {
            Self::Pair(code) => code.as_bytes(),
            Self::Reconnect => &[],
        }
    }
}

/// Room to peer identity. Callers choose where a pin lives.
pub trait PinStore {
    fn get(&self, room: &[u8]) -> Option<PublicKey>;
    fn put(&mut self, room: &[u8], key: PublicKey) -> std::io::Result<()>;
}

/// Process-local pins. `Debug` is the count only.
#[derive(Default)]
pub struct MemoryPins {
    map: HashMap<Vec<u8>, PublicKey>,
}

impl fmt::Debug for MemoryPins {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MemoryPins(len={})", self.map.len())
    }
}

impl PinStore for MemoryPins {
    fn get(&self, room: &[u8]) -> Option<PublicKey> {
        self.map.get(room).copied()
    }

    fn put(&mut self, room: &[u8], key: PublicKey) -> std::io::Result<()> {
        self.map.insert(room.to_vec(), key);
        Ok(())
    }
}

/// Pins as 32-byte public keys at `<base>/.hisyocode/e2e/pins/<room-hex>`.
///
/// `base` is the directory from `hisyocode_core::sys::home_dir`, or a directory the
/// caller supplies. Tests pass a temporary directory. Pairing overwrites the pin.
/// `revoke` deletes it. `Debug` is a fixed label.
///
/// Unix creates pin files as mode 0600 and the pin directory as mode 0700.
/// Windows inherits the per-user profile ACL from `%USERPROFILE%`.
/// A stricter Windows ACL needs another crate, so this crate does not set one.
pub struct FilePins {
    base: std::path::PathBuf,
}

impl fmt::Debug for FilePins {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FilePins")
    }
}

impl FilePins {
    pub fn new(base: impl Into<std::path::PathBuf>) -> Self {
        Self { base: base.into() }
    }

    /// Delete the pin for `room`. A missing pin is success.
    pub fn remove(&mut self, room: &[u8]) -> std::io::Result<()> {
        let Some(path) = disk::pin_path(&self.base, room) else {
            return Ok(());
        };
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// Revoke trust for `room` by deleting its pin.
    pub fn revoke(&mut self, room: &[u8]) -> std::io::Result<()> {
        self.remove(room)
    }
}

impl PinStore for FilePins {
    fn get(&self, room: &[u8]) -> Option<PublicKey> {
        let path = disk::pin_path(&self.base, room)?;
        match disk::read_key_file(&path) {
            Ok(Some(bytes)) => Some(PublicKey::from(*bytes)),
            _ => None,
        }
    }

    fn put(&mut self, room: &[u8], key: PublicKey) -> std::io::Result<()> {
        let name = disk::room_name(room).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "room")
        })?;
        let dir = disk::pins_dir(&self.base)?;
        disk::write_replacing(&dir, &name, key.as_bytes())
    }
}

pub(crate) fn is_hello(bytes: &[u8]) -> bool {
    bytes.len() == HELLO_LEN && bytes.first() == Some(&HELLO_TAG)
}

struct ParsedHello {
    mode: u8,
    ephemeral: PublicKey,
    identity: PublicKey,
}

/// One side's ephemeral offer plus the identity it will prove. `Debug` is the role only.
pub struct Handshake {
    role: Role,
    ephemeral: ReusableSecret,
    ephemeral_public: PublicKey,
    identity_public: PublicKey,
}

impl fmt::Debug for Handshake {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Handshake(role={:?})", self.role)
    }
}

/// Keys for one role after a hello is accepted. The caller pins `peer_identity` after confirm.
pub struct Established {
    pub channel: Channel,
    pub peer_identity: PublicKey,
}

impl Handshake {
    pub fn new(role: Role, identity: &Identity) -> Self {
        let ephemeral = ReusableSecret::random();
        let ephemeral_public = PublicKey::from(&ephemeral);
        Self {
            role,
            ephemeral,
            ephemeral_public,
            identity_public: identity.public(),
        }
    }

    pub fn hello(&self, mode: PairMode<'_>) -> [u8; HELLO_LEN] {
        let mut out = [0u8; HELLO_LEN];
        out[0] = HELLO_TAG;
        out[1] = mode.byte();
        out[2..34].copy_from_slice(self.ephemeral_public.as_bytes());
        out[34..66].copy_from_slice(self.identity_public.as_bytes());
        out
    }

    pub fn accept(
        self,
        identity: &Identity,
        peer_hello: &[u8],
        room: &[u8],
        mode: PairMode<'_>,
        pins: &impl PinStore,
    ) -> Result<Established, E2eError> {
        if identity.public() != self.identity_public {
            return Err(E2eError::Malformed);
        }
        let peer = parse_hello(peer_hello)?;
        if peer.mode != mode.byte() {
            return Err(E2eError::Malformed);
        }
        if matches!(mode, PairMode::Reconnect) {
            match pins.get(room) {
                Some(pinned) if pinned == peer.identity => {}
                _ => return Err(E2eError::PinMismatch),
            }
        }
        let (c2s, s2c) = derive_keys(
            self.role,
            &self.ephemeral,
            identity,
            &peer.ephemeral,
            &peer.identity,
            room,
            mode,
        );
        let (send, recv) = match self.role {
            Role::Client => (c2s, s2c),
            Role::Environment => (s2c, c2s),
        };
        Ok(Established {
            channel: Channel {
                role: self.role,
                room: room.to_vec(),
                send,
                recv,
                send_counter: 0,
                recv_counter: 0,
            },
            peer_identity: peer.identity,
        })
    }
}

fn parse_hello(bytes: &[u8]) -> Result<ParsedHello, E2eError> {
    if !is_hello(bytes) {
        return Err(E2eError::Malformed);
    }
    let mode = bytes[1];
    if mode != MODE_PAIR && mode != MODE_RECONNECT {
        return Err(E2eError::Malformed);
    }
    let mut ephemeral = [0u8; 32];
    let mut identity = [0u8; 32];
    ephemeral.copy_from_slice(&bytes[2..34]);
    identity.copy_from_slice(&bytes[34..66]);
    Ok(ParsedHello {
        mode,
        ephemeral: PublicKey::from(ephemeral),
        identity: PublicKey::from(identity),
    })
}

/// One direction's send and receive keys plus the next counters. `Debug` is the role only.
pub struct Channel {
    role: Role,
    room: Vec<u8>,
    send: Zeroizing<[u8; 32]>,
    recv: Zeroizing<[u8; 32]>,
    send_counter: u64,
    recv_counter: u64,
}

impl fmt::Debug for Channel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Channel(role={:?})", self.role)
    }
}

impl Channel {
    pub fn seal(&mut self, plaintext: &[u8]) -> Result<Frame, E2eError> {
        if self.send_counter == u64::MAX {
            return Err(E2eError::Exhausted);
        }
        let counter = self.send_counter;
        let dir = self.role.send_dir();
        let ciphertext = aead_seal(&self.send, &self.room, dir, counter, plaintext)?;
        self.send_counter += 1;
        Ok(Frame {
            dir,
            counter,
            ciphertext,
        })
    }

    pub fn open(&mut self, frame: &Frame) -> Result<Vec<u8>, E2eError> {
        if frame.dir != self.role.recv_dir() {
            return Err(E2eError::WrongDirection);
        }
        if frame.counter < self.recv_counter {
            return Err(E2eError::Replay);
        }
        if frame.counter > self.recv_counter {
            return Err(E2eError::OutOfOrder);
        }
        if self.recv_counter == u64::MAX {
            return Err(E2eError::Exhausted);
        }
        let plaintext = aead_open(&self.recv, &self.room, frame)?;
        self.recv_counter += 1;
        Ok(plaintext)
    }

    #[cfg(test)]
    fn force_send_counter(&mut self, counter: u64) {
        self.send_counter = counter;
    }

    #[cfg(test)]
    fn force_recv_counter(&mut self, counter: u64) {
        self.recv_counter = counter;
    }
}

fn dh_bytes(shared: &x25519_dalek::SharedSecret) -> Zeroizing<[u8; 32]> {
    let mut bytes = Zeroizing::new([0u8; 32]);
    bytes.copy_from_slice(shared.as_bytes());
    bytes
}

fn derive_keys(
    role: Role,
    ephemeral: &ReusableSecret,
    identity: &Identity,
    peer_ephemeral: &PublicKey,
    peer_identity: &PublicKey,
    room: &[u8],
    mode: PairMode<'_>,
) -> (Zeroizing<[u8; 32]>, Zeroizing<[u8; 32]>) {
    let local_ephemeral = PublicKey::from(ephemeral);
    let local_identity = identity.public();
    let (e_env, e_cli, s_env, s_cli, dh1, dh2, dh3) = match role {
        Role::Environment => {
            let dh1 = dh_bytes(&ephemeral.diffie_hellman(peer_ephemeral));
            let dh2 = dh_bytes(&identity.secret.diffie_hellman(peer_ephemeral));
            let dh3 = dh_bytes(&ephemeral.diffie_hellman(peer_identity));
            (
                &local_ephemeral,
                peer_ephemeral,
                &local_identity,
                peer_identity,
                dh1,
                dh2,
                dh3,
            )
        }
        Role::Client => {
            let dh1 = dh_bytes(&ephemeral.diffie_hellman(peer_ephemeral));
            let dh2 = dh_bytes(&ephemeral.diffie_hellman(peer_identity));
            let dh3 = dh_bytes(&identity.secret.diffie_hellman(peer_ephemeral));
            (
                peer_ephemeral,
                &local_ephemeral,
                peer_identity,
                &local_identity,
                dh1,
                dh2,
                dh3,
            )
        }
    };
    let code = mode.code();
    let mut ikm = Zeroizing::new(Vec::with_capacity(96 + code.len()));
    ikm.extend_from_slice(&dh1[..]);
    ikm.extend_from_slice(&dh2[..]);
    ikm.extend_from_slice(&dh3[..]);
    ikm.extend_from_slice(code);
    let hk = Hkdf::<Sha256>::new(Some(room), &ikm);
    let suffix_info = |suffix: &[u8]| info(mode.byte(), e_env, e_cli, s_env, s_cli, suffix);
    let c2s = expand32(&hk, &suffix_info(INFO_C2S));
    let s2c = expand32(&hk, &suffix_info(INFO_S2C));
    (c2s, s2c)
}

fn info(
    mode: u8,
    e_env: &PublicKey,
    e_cli: &PublicKey,
    s_env: &PublicKey,
    s_cli: &PublicKey,
    suffix: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(INFO_PREFIX.len() + 1 + 128 + suffix.len());
    out.extend_from_slice(INFO_PREFIX);
    out.push(mode);
    out.extend_from_slice(e_env.as_bytes());
    out.extend_from_slice(e_cli.as_bytes());
    out.extend_from_slice(s_env.as_bytes());
    out.extend_from_slice(s_cli.as_bytes());
    out.extend_from_slice(suffix);
    out
}

fn expand32(hk: &Hkdf<Sha256>, info: &[u8]) -> Zeroizing<[u8; 32]> {
    let mut okm = Zeroizing::new([0u8; 32]);
    hk.expand(info, &mut okm[..])
        .unwrap_or_else(|_| panic!("hkdf"));
    okm
}

fn nonce(dir: Direction, counter: u64) -> [u8; 12] {
    let mut out = [0u8; 12];
    out[..4].copy_from_slice(&dir.tag());
    out[4..].copy_from_slice(&counter.to_be_bytes());
    out
}

fn aad(room: &[u8], dir: Direction, counter: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(room.len() + 1 + 8);
    out.extend_from_slice(room);
    out.push(dir as u8);
    out.extend_from_slice(&counter.to_be_bytes());
    out
}

fn aead_seal(
    key: &[u8; 32],
    room: &[u8],
    dir: Direction,
    counter: u64,
    plaintext: &[u8],
) -> Result<Vec<u8>, E2eError> {
    let key_bytes = Zeroizing::new(*key);
    let cipher = ChaCha20Poly1305::new(GenericArray::from_slice(&key_bytes[..]));
    let nonce_bytes = nonce(dir, counter);
    let aad = aad(room, dir, counter);
    cipher
        .encrypt(
            GenericArray::from_slice(&nonce_bytes),
            Payload {
                msg: plaintext,
                aad: &aad,
            },
        )
        .map_err(|_| E2eError::Tampered)
}

fn aead_open(key: &[u8; 32], room: &[u8], frame: &Frame) -> Result<Vec<u8>, E2eError> {
    let key_bytes = Zeroizing::new(*key);
    let cipher = ChaCha20Poly1305::new(GenericArray::from_slice(&key_bytes[..]));
    let nonce_bytes = nonce(frame.dir, frame.counter);
    let aad = aad(room, frame.dir, frame.counter);
    cipher
        .decrypt(
            GenericArray::from_slice(&nonce_bytes),
            Payload {
                msg: &frame.ciphertext,
                aad: &aad,
            },
        )
        .map_err(|_| E2eError::Tampered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pairing::{Issuer, OsIssuer};

    fn fresh_code() -> PairingCode {
        let mut issuer = OsIssuer;
        issuer.code()
    }

    fn pair(room: &[u8], code: &PairingCode) -> (Channel, Channel) {
        let env_id = Identity::new();
        let client_id = Identity::new();
        let env_hs = Handshake::new(Role::Environment, &env_id);
        let client_hs = Handshake::new(Role::Client, &client_id);
        let env_hello = env_hs.hello(PairMode::Pair(code));
        let client_hello = client_hs.hello(PairMode::Pair(code));
        let pins = MemoryPins::default();
        let env = match env_hs.accept(&env_id, &client_hello, room, PairMode::Pair(code), &pins) {
            Ok(opened) => opened.channel,
            Err(_) => panic!("mismatch"),
        };
        let client = match client_hs.accept(&client_id, &env_hello, room, PairMode::Pair(code), &pins)
        {
            Ok(opened) => opened.channel,
            Err(_) => panic!("mismatch"),
        };
        (env, client)
    }

    fn poke_hello(hello: &mut [u8], ephemeral: &PublicKey, identity: &PublicKey) {
        hello[2..34].copy_from_slice(ephemeral.as_bytes());
        hello[34..66].copy_from_slice(identity.as_bytes());
    }

    fn must_seal(channel: &mut Channel, plaintext: &[u8]) -> Frame {
        match channel.seal(plaintext) {
            Ok(frame) => frame,
            Err(_) => panic!("mismatch"),
        }
    }

    fn must_open(channel: &mut Channel, frame: &Frame) -> Vec<u8> {
        match channel.open(frame) {
            Ok(plain) => plain,
            Err(_) => panic!("mismatch"),
        }
    }

    fn same(got: &[u8], want: &[u8]) {
        if got != want {
            panic!("mismatch");
        }
    }

    fn expect_err(result: Result<Vec<u8>, E2eError>, label: &str) {
        match result {
            Err(err) => assert_eq!(err.as_str(), label),
            Ok(_) => panic!("mismatch"),
        }
    }

    fn hides(frame: &Frame, plaintext: &[u8]) {
        if frame.ciphertext.len() != plaintext.len().saturating_add(16) {
            panic!("mismatch");
        }
        if plaintext.is_empty()
            || frame.ciphertext.windows(plaintext.len()).any(|window| window == plaintext)
        {
            panic!("mismatch");
        }
    }

    fn hex(bytes: &[u8]) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
        out
    }

    fn expect_label(rendered: &str, label: &str, banned: &[&str]) {
        if rendered != label {
            panic!("redaction");
        }
        for secret in banned {
            if !secret.is_empty() && rendered.contains(secret) {
                panic!("redaction");
            }
        }
    }

    #[test]
    fn round_trip_both_directions() {
        let code = fresh_code();
        let (mut env, mut client) = pair(b"room-round", &code);
        let client_msgs: [&[u8]; 3] = [
            b"client-body-alpha",
            b"client-body-bravo",
            b"client-body-charlie",
        ];
        let mut previous: Option<Vec<u8>> = None;
        for (index, msg) in client_msgs.iter().enumerate() {
            let frame = must_seal(&mut client, msg);
            if frame.dir != Direction::C2s || frame.counter != index as u64 {
                panic!("mismatch");
            }
            hides(&frame, msg);
            if previous.as_ref().is_some_and(|prior| prior == &frame.ciphertext) {
                panic!("mismatch");
            }
            previous = Some(frame.ciphertext.clone());
            same(&must_open(&mut env, &frame), msg);
        }
        let env_msgs: [&[u8]; 3] = [
            b"env-body-alpha",
            b"env-body-bravo",
            b"env-body-charlie",
        ];
        previous = None;
        for (index, msg) in env_msgs.iter().enumerate() {
            let frame = must_seal(&mut env, msg);
            if frame.dir != Direction::S2c || frame.counter != index as u64 {
                panic!("mismatch");
            }
            hides(&frame, msg);
            if previous.as_ref().is_some_and(|prior| prior == &frame.ciphertext) {
                panic!("mismatch");
            }
            previous = Some(frame.ciphertext.clone());
            same(&must_open(&mut client, &frame), msg);
        }
    }

    #[test]
    fn second_open_is_replay() {
        let code = fresh_code();
        let (mut env, mut client) = pair(b"room-replay", &code);
        let frame = must_seal(&mut client, b"once-only-body");
        same(&must_open(&mut env, &frame), b"once-only-body");
        expect_err(env.open(&frame), "replay");
        let next = must_seal(&mut client, b"after-replay-body");
        same(&must_open(&mut env, &next), b"after-replay-body");
    }

    #[test]
    fn out_of_order_is_rejected_and_zero_still_opens() {
        let code = fresh_code();
        let (mut env, mut client) = pair(b"room-order", &code);
        let first = must_seal(&mut client, b"order-body-zero");
        let second = must_seal(&mut client, b"order-body-one");
        expect_err(env.open(&second), "out of order");
        same(&must_open(&mut env, &first), b"order-body-zero");
        same(&must_open(&mut env, &second), b"order-body-one");
    }

    #[test]
    fn tampered_fields_are_rejected_and_genuine_still_opens() {
        let code = fresh_code();
        let (mut env, mut client) = pair(b"room-tamper", &code);
        let frame = must_seal(&mut client, b"genuine-body-aa");
        let mut bad_ct = frame.clone();
        bad_ct.ciphertext[0] ^= 0xff;
        expect_err(env.open(&bad_ct), "tampered");
        let mut bad_counter = frame.clone();
        bad_counter.counter = frame.counter.wrapping_add(1);
        expect_err(env.open(&bad_counter), "out of order");
        let mut bad_dir = frame.clone();
        bad_dir.dir = Direction::S2c;
        expect_err(env.open(&bad_dir), "wrong direction");
        same(&must_open(&mut env, &frame), b"genuine-body-aa");
    }

    #[test]
    fn client_rejects_its_own_direction() {
        let code = fresh_code();
        let (_env, mut client) = pair(b"room-dir", &code);
        let frame = must_seal(&mut client, b"client-own-body");
        expect_err(client.open(&frame), "wrong direction");
    }

    #[test]
    fn different_room_or_code_fails() {
        let code = fresh_code();
        let other = fresh_code();
        if code == other {
            panic!("mismatch");
        }
        let (mut env, mut client) = {
            let env_id = Identity::new();
            let client_id = Identity::new();
            let env_hs = Handshake::new(Role::Environment, &env_id);
            let client_hs = Handshake::new(Role::Client, &client_id);
            let env_hello = env_hs.hello(PairMode::Pair(&code));
            let client_hello = client_hs.hello(PairMode::Pair(&code));
            let pins = MemoryPins::default();
            let env = match env_hs.accept(
                &env_id,
                &client_hello,
                b"room-left",
                PairMode::Pair(&code),
                &pins,
            ) {
                Ok(opened) => opened.channel,
                Err(_) => panic!("mismatch"),
            };
            let client = match client_hs.accept(
                &client_id,
                &env_hello,
                b"room-right",
                PairMode::Pair(&code),
                &pins,
            ) {
                Ok(opened) => opened.channel,
                Err(_) => panic!("mismatch"),
            };
            (env, client)
        };
        let frame = must_seal(&mut client, b"room-split-body");
        expect_err(env.open(&frame), "tampered");

        let (mut env, mut client) = {
            let env_id = Identity::new();
            let client_id = Identity::new();
            let env_hs = Handshake::new(Role::Environment, &env_id);
            let client_hs = Handshake::new(Role::Client, &client_id);
            let env_hello = env_hs.hello(PairMode::Pair(&code));
            let client_hello = client_hs.hello(PairMode::Pair(&other));
            let pins = MemoryPins::default();
            let env = match env_hs.accept(
                &env_id,
                &client_hello,
                b"room-same",
                PairMode::Pair(&code),
                &pins,
            ) {
                Ok(opened) => opened.channel,
                Err(_) => panic!("mismatch"),
            };
            let client = match client_hs.accept(
                &client_id,
                &env_hello,
                b"room-same",
                PairMode::Pair(&other),
                &pins,
            ) {
                Ok(opened) => opened.channel,
                Err(_) => panic!("mismatch"),
            };
            (env, client)
        };
        let frame = must_seal(&mut client, b"code-split-body");
        expect_err(env.open(&frame), "tampered");
    }

    #[test]
    fn substituted_public_keys_do_not_interoperate() {
        let code = fresh_code();
        let room = b"room-mitm";
        let env_id = Identity::new();
        let client_id = Identity::new();
        let mitm_ephemeral = Identity::new();
        let mitm_identity = Identity::new();
        let env_hs = Handshake::new(Role::Environment, &env_id);
        let client_hs = Handshake::new(Role::Client, &client_id);
        let mut env_hello = env_hs.hello(PairMode::Pair(&code));
        let mut client_hello = client_hs.hello(PairMode::Pair(&code));
        poke_hello(&mut env_hello, &mitm_ephemeral.public(), &mitm_identity.public());
        poke_hello(
            &mut client_hello,
            &mitm_ephemeral.public(),
            &mitm_identity.public(),
        );
        let pins = MemoryPins::default();
        let mut env = match env_hs.accept(&env_id, &client_hello, room, PairMode::Pair(&code), &pins)
        {
            Ok(opened) => opened.channel,
            Err(_) => panic!("mismatch"),
        };
        let mut client =
            match client_hs.accept(&client_id, &env_hello, room, PairMode::Pair(&code), &pins) {
                Ok(opened) => opened.channel,
                Err(_) => panic!("mismatch"),
            };
        let from_env = must_seal(&mut env, b"env-forward-body");
        expect_err(client.open(&from_env), "tampered");
        let from_client = must_seal(&mut client, b"client-forward-body");
        expect_err(env.open(&from_client), "tampered");
    }

    #[test]
    fn encode_round_trip_and_short_input_is_malformed() {
        let code = fresh_code();
        let (_env, mut client) = pair(b"room-frame", &code);
        let frame = must_seal(&mut client, b"frame-body-text");
        let decoded = match Frame::decode(&frame.encode()) {
            Ok(decoded) => decoded,
            Err(_) => panic!("mismatch"),
        };
        if decoded != frame {
            panic!("mismatch");
        }
        match Frame::decode(&[]) {
            Err(err) => assert_eq!(err.as_str(), "malformed"),
            Ok(_) => panic!("mismatch"),
        }
        match Frame::decode(&[1, 0, 0, 0, 0, 0, 0, 0]) {
            Err(err) => assert_eq!(err.as_str(), "malformed"),
            Ok(_) => panic!("mismatch"),
        }
        match Frame::decode(&[0, 0, 0, 0, 0, 0, 0, 0, 0]) {
            Err(err) => assert_eq!(err.as_str(), "malformed"),
            Ok(_) => panic!("mismatch"),
        }
    }

    #[test]
    fn debug_is_a_fixed_label() {
        let code = fresh_code();
        let client_id = Identity::new();
        let env_id = Identity::new();
        let client_hs = Handshake::new(Role::Client, &client_id);
        let env_hs = Handshake::new(Role::Environment, &env_id);
        let client_hello = client_hs.hello(PairMode::Pair(&code));
        let env_hello = env_hs.hello(PairMode::Pair(&code));
        let client_hex = hex(&client_hello[2..66]);
        let env_hex = hex(&env_hello[2..66]);
        let id_hex = hex(client_id.public().as_bytes());
        let code_text = match std::str::from_utf8(code.as_bytes()) {
            Ok(text) => text.to_string(),
            Err(_) => String::new(),
        };
        let banned = [
            client_hex.as_str(),
            env_hex.as_str(),
            id_hex.as_str(),
            code_text.as_str(),
        ];
        expect_label(&format!("{client_id:?}"), "Identity", &banned);
        expect_label(&format!("{env_id:?}"), "Identity", &banned);
        expect_label(&format!("{client_hs:?}"), "Handshake(role=Client)", &banned);
        expect_label(
            &format!("{env_hs:?}"),
            "Handshake(role=Environment)",
            &banned,
        );
        let pins = MemoryPins::default();
        expect_label(&format!("{pins:?}"), "MemoryPins(len=0)", &banned);
        let client = match client_hs.accept(
            &client_id,
            &env_hello,
            b"room-debug",
            PairMode::Pair(&code),
            &pins,
        ) {
            Ok(opened) => opened.channel,
            Err(_) => panic!("mismatch"),
        };
        let env = match env_hs.accept(
            &env_id,
            &client_hello,
            b"room-debug",
            PairMode::Pair(&code),
            &pins,
        ) {
            Ok(opened) => opened.channel,
            Err(_) => panic!("mismatch"),
        };
        expect_label(&format!("{client:?}"), "Channel(role=Client)", &banned);
        expect_label(&format!("{env:?}"), "Channel(role=Environment)", &banned);
    }

    #[test]
    fn seal_refuses_when_counter_is_exhausted() {
        let code = fresh_code();
        let (mut env, _client) = pair(b"room-exhaust", &code);
        env.force_send_counter(u64::MAX);
        match env.seal(b"refused-body") {
            Err(err) => assert_eq!(err.as_str(), "exhausted"),
            Ok(_) => panic!("mismatch"),
        }
        env.force_send_counter(u64::MAX - 1);
        let frame = must_seal(&mut env, b"last-counter-body");
        if frame.counter != u64::MAX - 1 {
            panic!("mismatch");
        }
        match env.seal(b"past-counter-body") {
            Err(err) => assert_eq!(err.as_str(), "exhausted"),
            Ok(_) => panic!("mismatch"),
        }
    }

    #[test]
    fn open_refuses_when_recv_counter_is_exhausted() {
        let code = fresh_code();
        let (mut env, _client) = pair(b"room-recv-exhaust", &code);
        env.force_recv_counter(u64::MAX);
        let frame = Frame {
            dir: Direction::C2s,
            counter: u64::MAX,
            ciphertext: vec![1, 2, 3, 4],
        };
        match env.open(&frame) {
            Err(err) => assert_eq!(err, E2eError::Exhausted),
            Ok(_) => panic!("mismatch"),
        }
    }

    #[test]
    fn malformed_hello_is_rejected() {
        let code = fresh_code();
        let env_id = Identity::new();
        let client_id = Identity::new();
        let env_hs = Handshake::new(Role::Environment, &env_id);
        let client_hs = Handshake::new(Role::Client, &client_id);
        let hello = client_hs.hello(PairMode::Pair(&code));
        let pins = MemoryPins::default();
        let short = &hello[..65];
        match env_hs.accept(&env_id, short, b"room-hello", PairMode::Pair(&code), &pins) {
            Err(err) => assert_eq!(err.as_str(), "malformed"),
            Ok(_) => panic!("mismatch"),
        }
        let env_hs = Handshake::new(Role::Environment, &env_id);
        let mut bad_mode = hello;
        bad_mode[1] = 9;
        match env_hs.accept(&env_id, &bad_mode, b"room-hello", PairMode::Pair(&code), &pins) {
            Err(err) => assert_eq!(err.as_str(), "malformed"),
            Ok(_) => panic!("mismatch"),
        }
        let _ = client_id;
    }

    #[test]
    fn reconnect_requires_the_pinned_identity() {
        let room = b"room-pin";
        let env_id = Identity::new();
        let client_id = Identity::new();
        let env_hs = Handshake::new(Role::Environment, &env_id);
        let client_hs = Handshake::new(Role::Client, &client_id);
        let client_hello = client_hs.hello(PairMode::Reconnect);
        let mut env_pins = MemoryPins::default();
        let mut client_pins = MemoryPins::default();
        match env_hs.accept(
            &env_id,
            &client_hello,
            room,
            PairMode::Reconnect,
            &env_pins,
        ) {
            Err(err) => assert_eq!(err.as_str(), "pin mismatch"),
            Ok(_) => panic!("mismatch"),
        }
        let env_hs = Handshake::new(Role::Environment, &env_id);
        let stranger = Identity::new();
        env_pins.put(room, stranger.public()).unwrap();
        client_pins.put(room, env_id.public()).unwrap();
        match env_hs.accept(
            &env_id,
            &client_hello,
            room,
            PairMode::Reconnect,
            &env_pins,
        ) {
            Err(err) => assert_eq!(err.as_str(), "pin mismatch"),
            Ok(_) => panic!("mismatch"),
        }
        let env_hs = Handshake::new(Role::Environment, &env_id);
        let client_hs = Handshake::new(Role::Client, &client_id);
        let env_hello = env_hs.hello(PairMode::Reconnect);
        let client_hello = client_hs.hello(PairMode::Reconnect);
        env_pins.put(room, client_id.public()).unwrap();
        let mut env = match env_hs.accept(
            &env_id,
            &client_hello,
            room,
            PairMode::Reconnect,
            &env_pins,
        ) {
            Ok(opened) => opened.channel,
            Err(_) => panic!("mismatch"),
        };
        let mut client = match client_hs.accept(
            &client_id,
            &env_hello,
            room,
            PairMode::Reconnect,
            &client_pins,
        ) {
            Ok(opened) => opened.channel,
            Err(_) => panic!("mismatch"),
        };
        let frame = must_seal(&mut client, b"reconnect-body");
        same(&must_open(&mut env, &frame), b"reconnect-body");
    }

    fn scratch() -> Scratch {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("hisyocode-e2e-id-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Scratch(path)
    }

    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn load_or_create_reloads_the_same_public_key() {
        let dir = scratch();
        let first = Identity::load_or_create(dir.path()).unwrap();
        let second = Identity::load_or_create(dir.path()).unwrap();
        if first.public().as_bytes() != second.public().as_bytes() {
            panic!("reloaded public key differs");
        }
        let len = std::fs::metadata(dir.path().join(".hisyocode/e2e/identity"))
            .unwrap()
            .len();
        assert_eq!(len, 32);
    }

    #[cfg(unix)]
    #[test]
    fn identity_file_and_dirs_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch();
        Identity::load_or_create(dir.path()).unwrap();
        let mode = |rel: &str| {
            std::fs::metadata(dir.path().join(rel))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode(".hisyocode"), 0o700);
        assert_eq!(mode(".hisyocode/e2e"), 0o700);
        assert_eq!(mode(".hisyocode/e2e/identity"), 0o600);
    }

    #[test]
    fn wrong_length_identity_is_left_unchanged() {
        for len in [0usize, 31, 33] {
            let dir = scratch();
            let path = dir.path().join(".hisyocode/e2e/identity");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let original = vec![0x5Au8; len];
            std::fs::write(&path, &original).unwrap();
            let err = Identity::load_or_create(dir.path()).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
            let got = std::fs::read(&path).unwrap();
            if got != original {
                panic!("corrupt identity file was modified");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn pin_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch();
        let room = b"room-mode";
        let mut pins = FilePins::new(dir.path());
        pins.put(room, Identity::new().public()).unwrap();
        let path = dir.path().join(".hisyocode/e2e/pins").join(hex(room));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = std::fs::metadata(dir.path().join(".hisyocode/e2e/pins"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
    }

    #[test]
    fn file_pins_round_trip_survives_a_new_store() {
        let dir = scratch();
        let room = b"room-file-pin";
        let first = Identity::new().public();
        let second = Identity::new().public();
        let mut pins = FilePins::new(dir.path());
        pins.put(room, first).unwrap();
        if pins.get(room) != Some(first) {
            panic!("mismatch");
        }
        pins.put(room, second).unwrap();
        let path = dir.path().join(".hisyocode/e2e/pins").join(hex(room));
        let stored = std::fs::read(&path).unwrap();
        if stored.as_slice() != second.as_bytes() {
            panic!("mismatch");
        }
        let mut reloaded = FilePins::new(dir.path());
        if reloaded.get(room) != Some(second) {
            panic!("mismatch");
        }
        let rendered = format!("{reloaded:?}");
        let secret = hex(second.as_bytes());
        expect_label(&rendered, "FilePins", &[secret.as_str()]);
        reloaded.remove(room).unwrap();
        if reloaded.get(room).is_some() || FilePins::new(dir.path()).get(room).is_some() {
            panic!("mismatch");
        }
        reloaded.remove(room).unwrap();
        pins.revoke(room).unwrap();
        pins.put(room, first).unwrap();
        pins.revoke(room).unwrap();
        if FilePins::new(dir.path()).get(room).is_some() {
            panic!("mismatch");
        }
    }
}
