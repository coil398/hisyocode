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
        std::fs::hard_link(tmp, dest)?;
        let _ = std::fs::remove_file(tmp);
        Ok(())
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
mod tests;
