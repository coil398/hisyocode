use std::collections::HashMap;
use std::fmt;
use std::time::{Duration, SystemTime};

/// One-time pairing code. `Debug` and `Display` show length only.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct PairingCode(Secret);

/// Short-lived ticket minted by a successful redeem. Distinct from [`PairingCode`].
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Ticket(Secret);

#[derive(Clone, PartialEq, Eq, Hash)]
struct Secret(String);

impl Secret {
    fn new(text: String) -> Self {
        if text.is_empty() {
            panic!("empty");
        }
        Self(text)
    }

    fn len(&self) -> usize {
        self.0.len()
    }
}

fn write_redacted(f: &mut fmt::Formatter<'_>, kind: &str, len: usize) -> fmt::Result {
    write!(f, "{kind}(len={len})")
}

impl fmt::Debug for PairingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_redacted(f, "PairingCode", self.0.len())
    }
}

impl fmt::Display for PairingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_redacted(f, "PairingCode", self.0.len())
    }
}

impl fmt::Debug for Ticket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_redacted(f, "Ticket", self.0.len())
    }
}

impl fmt::Display for Ticket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_redacted(f, "Ticket", self.0.len())
    }
}

impl PairingCode {
    fn new(text: String) -> Self {
        Self(Secret::new(text))
    }

    /// Wraps non-empty text as a redacted code. Empty text is `None`.
    pub fn parse(text: &str) -> Option<Self> {
        if text.is_empty() {
            None
        } else {
            Some(Self::new(text.to_string()))
        }
    }

    #[cfg(test)]
    pub(crate) fn from_text(text: impl Into<String>) -> Self {
        Self::new(text.into())
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        self.0.0.as_bytes()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.0.len()
    }

    #[cfg(test)]
    fn same_secret(&self, ticket: &Ticket) -> bool {
        self.0 == ticket.0
    }
}

impl Ticket {
    fn new(text: String) -> Self {
        Self(Secret::new(text))
    }

    #[cfg(test)]
    pub(crate) fn from_text(text: impl Into<String>) -> Self {
        Self::new(text.into())
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.0.len()
    }

    pub(crate) fn as_wire(&self) -> &str {
        &self.0 .0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RedeemError {
    Expired,
    AlreadyUsed,
    NotFound,
}

impl RedeemError {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Expired => "expired",
            Self::AlreadyUsed => "already used",
            Self::NotFound => "not found",
        }
    }
}

impl fmt::Display for RedeemError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TicketError {
    Expired,
    AlreadyUsed,
    NotFound,
}

impl TicketError {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Expired => "expired",
            Self::AlreadyUsed => "already used",
            Self::NotFound => "not found",
        }
    }
}

impl fmt::Display for TicketError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// HTTP の MCP 用。書き込みは明示したときだけ。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenScope {
    Read,
    Write,
}

impl TokenScope {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "read" => Some(Self::Read),
            "write" => Some(Self::Write),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
        }
    }

    pub fn allows_write(self) -> bool {
        matches!(self, Self::Write)
    }
}

impl fmt::Display for TokenScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

enum CodePhase {
    Open { expires_at: SystemTime },
    Spent,
}

#[derive(Clone, Copy)]
enum TicketPhase {
    Open {
        expires_at: SystemTime,
        scope: TokenScope,
        reusable: bool,
    },
    Spent,
}

/// Supplies pairing codes and tickets. Tests inject values. Production uses [`OsIssuer`].
pub trait Issuer {
    fn code(&mut self) -> PairingCode;
    fn ticket(&mut self) -> Ticket;
}

/// Draws codes and tickets from the operating system. Not a function of pid or time.
#[derive(Debug, Default)]
pub struct OsIssuer;

impl Issuer for OsIssuer {
    fn code(&mut self) -> PairingCode {
        PairingCode::new(random_token())
    }

    fn ticket(&mut self) -> Ticket {
        Ticket::new(random_token())
    }
}

fn random_token() -> String {
    let mut bytes = [0u8; 16];
    read_entropy(&mut bytes);
    let mut out = String::with_capacity(bytes.len() * 2);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

#[cfg(unix)]
pub(crate) fn read_entropy(buf: &mut [u8]) {
    use std::io::Read;
    let mut file = std::fs::File::open("/dev/urandom").unwrap_or_else(|_| panic!("entropy"));
    file.read_exact(buf).unwrap_or_else(|_| panic!("entropy"));
}

#[cfg(windows)]
pub(crate) fn read_entropy(buf: &mut [u8]) {
    #[link(name = "advapi32")]
    extern "system" {
        fn SystemFunction036(random_buffer: *mut u8, random_buffer_length: u32) -> u8;
    }
    // SAFETY: `buf` is a valid mutable slice and its length fits in `u32` (callers pass 16 or 32 bytes).
    let ok = unsafe { SystemFunction036(buf.as_mut_ptr(), buf.len() as u32) };
    if ok == 0 {
        panic!("entropy");
    }
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn read_entropy(buf: &mut [u8]) {
    let _ = buf;
    panic!("entropy");
}

/// In-memory one-time pairing codes and the tickets they mint.
pub struct Pairing<I> {
    issuer: I,
    ticket_ttl: Duration,
    codes: HashMap<PairingCode, CodePhase>,
    tickets: HashMap<Ticket, TicketPhase>,
    phone_claimed: std::collections::HashSet<Ticket>,
}

impl<I> Pairing<I> {
    pub fn new(issuer: I, ticket_ttl: Duration) -> Self {
        Self {
            issuer,
            ticket_ttl,
            codes: HashMap::new(),
            tickets: HashMap::new(),
            phone_claimed: Default::default(),
        }
    }

    pub fn ticket_count(&self) -> usize {
        self.tickets.len()
    }

    pub fn ticket_expiry(&self, ticket: &Ticket) -> Option<SystemTime> {
        match self.tickets.get(ticket) {
            Some(TicketPhase::Open { expires_at, .. }) => Some(*expires_at),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn one_shot_ticket_for_test(&mut self, now: SystemTime, scope: TokenScope) -> Ticket
    where
        I: Issuer,
    {
        let ticket = self.mint_ticket();
        let expires_at = now.checked_add(self.ticket_ttl).unwrap_or_else(|| panic!("ttl"));
        self.tickets.insert(
            ticket.clone(),
            TicketPhase::Open {
                expires_at,
                scope,
                reusable: false,
            },
        );
        ticket
    }
}

impl<I: Issuer> Pairing<I> {
    pub fn issue(&mut self, now: SystemTime, ttl: Duration) -> PairingCode {
        self.prune(now);
        let expires_at = now.checked_add(ttl).unwrap_or_else(|| panic!("ttl"));
        for _ in 0..8 {
            let code = self.issuer.code();
            if !self.codes.contains_key(&code) {
                self.codes
                    .insert(code.clone(), CodePhase::Open { expires_at });
                return code;
            }
        }
        panic!("empty");
    }

    pub fn check_open(&self, code: &PairingCode, now: SystemTime) -> Result<(), RedeemError> {
        match self.codes.get(code) {
            None => Err(RedeemError::NotFound),
            Some(CodePhase::Spent) => Err(RedeemError::AlreadyUsed),
            Some(CodePhase::Open { expires_at }) if *expires_at <= now => Err(RedeemError::Expired),
            Some(CodePhase::Open { .. }) => Ok(()),
        }
    }

    pub fn prune(&mut self, now: SystemTime) {
        self.codes.retain(|_, phase| {
            !matches!(phase, CodePhase::Open { expires_at } if *expires_at <= now)
        });
        if self.codes.len() > 1024 {
            self.codes.retain(|_, phase| !matches!(phase, CodePhase::Spent));
        }
        self.tickets.retain(|_, phase| {
            !matches!(phase, TicketPhase::Open { expires_at, .. } if *expires_at <= now)
        });
        self.phone_claimed.retain(|ticket| self.tickets.contains_key(ticket));
        if self.tickets.len() > 1024 {
            self.tickets.retain(|_, phase| !matches!(phase, TicketPhase::Spent));
        }
    }

    pub fn redeem(&mut self, code: &PairingCode, now: SystemTime) -> Result<Ticket, RedeemError> {
        self.check_open(code, now)?;
        self.prune(now);
        let ticket = self.mint_ticket();
        let expires_at = now
            .checked_add(self.ticket_ttl)
            .unwrap_or_else(|| panic!("ttl"));
        self.codes.insert(code.clone(), CodePhase::Spent);
        self.tickets.insert(
            ticket.clone(),
            TicketPhase::Open {
                expires_at,
                scope: TokenScope::Write,
                reusable: false,
            },
        );
        Ok(ticket)
    }

    /// relay の初回ペアで使う。`/pair` と同じ表を使用済みにするので、どちらかで一度使ったコードはもう一方で通らない。
    pub fn claim_for_relay(&mut self, code: &PairingCode, now: SystemTime) -> Result<(), RedeemError> {
        self.check_open(code, now)?;
        self.prune(now);
        self.codes.insert(code.clone(), CodePhase::Spent);
        Ok(())
    }

    /// A share ticket can enroll one phone and still serve existing browser clients.
    pub(crate) fn claim_for_phone(&mut self, code: &PairingCode, now: SystemTime) -> Result<(), RedeemError> {
        if self.check_open(code, now).is_ok() {
            return self.claim_for_relay(code, now);
        }
        let presented = std::str::from_utf8(code.as_bytes()).map_err(|_| RedeemError::NotFound)?;
        if self.inspect_ticket(presented, now) != Ok(TokenScope::Write) {
            return Err(RedeemError::NotFound);
        }
        if !self.phone_claimed.insert(Ticket::new(presented.to_owned())) {
            return Err(RedeemError::AlreadyUsed);
        }
        Ok(())
    }

    /// HTTP MCP 用の再利用チケット。コードは一度だけ使え、期限まで Bearer として残る。
    pub fn redeem_access(
        &mut self,
        code: &PairingCode,
        now: SystemTime,
        scope: TokenScope,
        ttl: Duration,
    ) -> Result<Ticket, RedeemError> {
        self.check_open(code, now)?;
        self.prune(now);
        let ticket = self.mint_ticket();
        let expires_at = now.checked_add(ttl).unwrap_or_else(|| panic!("ttl"));
        self.codes.insert(code.clone(), CodePhase::Spent);
        self.tickets.insert(
            ticket.clone(),
            TicketPhase::Open {
                expires_at,
                scope,
                reusable: true,
            },
        );
        Ok(ticket)
    }

    /// 再利用チケットを期限まで何度でも見る。一度きりの WS チケットは対象外。
    pub fn inspect_ticket(&self, presented: &str, now: SystemTime) -> Result<TokenScope, TicketError> {
        if presented.is_empty() {
            return Err(TicketError::NotFound);
        }
        let ticket = Ticket::new(presented.to_string());
        match self.tickets.get(&ticket) {
            None => Err(TicketError::NotFound),
            Some(TicketPhase::Spent) => Err(TicketError::AlreadyUsed),
            Some(TicketPhase::Open { expires_at, .. }) if *expires_at <= now => {
                Err(TicketError::Expired)
            }
            Some(TicketPhase::Open { reusable: false, .. }) => Err(TicketError::NotFound),
            Some(TicketPhase::Open { scope, .. }) => Ok(*scope),
        }
    }

    /// One successful upgrade. Empty text is not a ticket. A spent ticket stays
    /// so a second presentation is [`TicketError::AlreadyUsed`].
    /// 再利用の HTTP チケットでは失敗する。
    pub fn consume_ticket(&mut self, presented: &str, now: SystemTime) -> Result<TokenScope, TicketError> {
        if presented.is_empty() {
            return Err(TicketError::NotFound);
        }
        let ticket = Ticket::new(presented.to_string());
        match self.tickets.get_mut(&ticket) {
            None => Err(TicketError::NotFound),
            Some(TicketPhase::Spent) => Err(TicketError::AlreadyUsed),
            Some(TicketPhase::Open { expires_at, .. }) if *expires_at <= now => {
                Err(TicketError::Expired)
            }
            Some(TicketPhase::Open { reusable: true, .. }) => Err(TicketError::NotFound),
            Some(phase) => {
                let scope = match *phase {
                    TicketPhase::Open { scope, .. } => scope,
                    TicketPhase::Spent => TokenScope::Write,
                };
                *phase = TicketPhase::Spent;
                Ok(scope)
            }
        }
    }

    fn mint_ticket(&mut self) -> Ticket {
        for _ in 0..8 {
            let ticket = self.issuer.ticket();
            if !self.tickets.contains_key(&ticket) {
                return ticket;
            }
        }
        panic!("empty");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct Scripted {
        codes: VecDeque<String>,
        tickets: VecDeque<String>,
    }

    impl Scripted {
        fn new(
            codes: impl IntoIterator<Item = String>,
            tickets: impl IntoIterator<Item = String>,
        ) -> Self {
            Self {
                codes: codes.into_iter().collect(),
                tickets: tickets.into_iter().collect(),
            }
        }
    }

    impl Issuer for Scripted {
        fn code(&mut self) -> PairingCode {
            let text = self.codes.pop_front().unwrap_or_else(|| panic!("empty"));
            PairingCode::new(text)
        }

        fn ticket(&mut self) -> Ticket {
            let text = self.tickets.pop_front().unwrap_or_else(|| panic!("empty"));
            Ticket::new(text)
        }
    }

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn pairing(code: &str, ticket: &str, ticket_ttl: Duration) -> Pairing<Scripted> {
        Pairing::new(
            Scripted::new([code.to_string()], [ticket.to_string()]),
            ticket_ttl,
        )
    }

    fn assert_label(rendered: &str, kind: &str, len: usize) {
        let label = format!("{kind}(len={len})");
        if rendered != label {
            panic!("redaction");
        }
    }

    fn assert_redacted(rendered: &str, plain: &str) {
        if rendered.contains(plain) {
            panic!("redaction");
        }
    }

    #[test]
    fn issue_redeem_once_returns_distinct_ticket() {
        let plain_code = "code-plain-aaa".to_string();
        let plain_ticket = "ticket-plain-bbb".to_string();
        let ticket_ttl = Duration::from_secs(45);
        let now = at(1_000);
        let mut pairing = pairing(&plain_code, &plain_ticket, ticket_ttl);
        let code = pairing.issue(now, Duration::from_secs(30));
        let ticket = match pairing.redeem(&code, now) {
            Ok(ticket) => ticket,
            Err(_) => panic!("mismatch"),
        };
        if code.len() == 0 || ticket.len() == 0 {
            panic!("empty");
        }
        if code.same_secret(&ticket) {
            panic!("mismatch");
        }
        if code.len() != plain_code.len() || ticket.len() != plain_ticket.len() {
            panic!("mismatch");
        }
        if pairing.ticket_count() != 1 {
            panic!("mismatch");
        }
        assert_eq!(pairing.ticket_expiry(&ticket), Some(now + ticket_ttl));
    }

    #[test]
    fn second_redeem_fails_and_stores_no_second_ticket() {
        let mut pairing = pairing("code-plain-once", "ticket-plain-once", Duration::from_secs(10));
        let now = at(2_000);
        let code = pairing.issue(now, Duration::from_secs(30));
        match pairing.redeem(&code, now) {
            Ok(_) => {}
            Err(_) => panic!("mismatch"),
        }
        let again = match pairing.redeem(&code, now) {
            Err(err) => err,
            Ok(_) => panic!("mismatch"),
        };
        assert_eq!(again.as_str(), "already used");
        assert_eq!(pairing.ticket_count(), 1);
    }

    #[test]
    fn redeem_at_and_after_ttl_is_expired() {
        let mut pairing = pairing("code-plain-old", "ticket-plain-old", Duration::from_secs(10));
        let now = at(3_000);
        let ttl = Duration::from_secs(30);
        let code = pairing.issue(now, ttl);
        let at_expiry = now + ttl;
        let at_boundary = match pairing.redeem(&code, at_expiry) {
            Err(err) => err,
            Ok(_) => panic!("mismatch"),
        };
        assert_eq!(at_boundary.as_str(), "expired");
        let later = match pairing.redeem(&code, at_expiry + Duration::from_secs(1)) {
            Err(err) => err,
            Ok(_) => panic!("mismatch"),
        };
        assert_eq!(later.as_str(), "expired");
        assert_eq!(pairing.ticket_count(), 0);
    }

    #[test]
    fn unknown_code_is_not_found_and_stores_nothing() {
        let mut pairing = pairing("code-plain-live", "ticket-plain-live", Duration::from_secs(10));
        let unknown = PairingCode::new("code-plain-unknown".to_string());
        let err = match pairing.redeem(&unknown, at(4_000)) {
            Err(err) => err,
            Ok(_) => panic!("mismatch"),
        };
        assert_eq!(err.as_str(), "not found");
        assert_eq!(pairing.ticket_count(), 0);
        assert_eq!(format!("{err}"), "not found");
    }

    #[test]
    fn debug_and_display_redact_code_and_ticket() {
        let plain_code = "code-plain-aaa".to_string();
        let plain_ticket = "ticket-plain-bbb".to_string();
        let mut pairing = pairing(&plain_code, &plain_ticket, Duration::from_secs(45));
        let now = at(5_000);
        let code = pairing.issue(now, Duration::from_secs(30));
        let ticket = match pairing.redeem(&code, now) {
            Ok(ticket) => ticket,
            Err(_) => panic!("mismatch"),
        };
        let code_debug = format!("{code:?}");
        let code_display = format!("{code}");
        let ticket_debug = format!("{ticket:?}");
        let ticket_display = format!("{ticket}");
        assert_redacted(&code_debug, &plain_code);
        assert_redacted(&code_display, &plain_code);
        assert_redacted(&ticket_debug, &plain_ticket);
        assert_redacted(&ticket_display, &plain_ticket);
        assert_redacted(&code_debug, &plain_ticket);
        assert_redacted(&ticket_debug, &plain_code);
        assert_label(&code_debug, "PairingCode", code.len());
        assert_label(&code_display, "PairingCode", code.len());
        assert_label(&ticket_debug, "Ticket", ticket.len());
        assert_label(&ticket_display, "Ticket", ticket.len());
    }

    #[test]
    fn os_issuer_issues_distinct_nonempty_codes() {
        let mut pairing = Pairing::new(OsIssuer, Duration::from_secs(30));
        let now = at(6_000);
        let ttl = Duration::from_secs(15);
        let first = pairing.issue(now, ttl);
        let second = pairing.issue(now, ttl);
        if first.len() == 0 || second.len() == 0 || first == second {
            panic!("mismatch");
        }
        assert_label(&format!("{first:?}"), "PairingCode", first.len());
        assert_label(&format!("{first}"), "PairingCode", first.len());
        let ticket = match pairing.redeem(&first, now) {
            Ok(ticket) => ticket,
            Err(_) => panic!("mismatch"),
        };
        if ticket.len() == 0 || first.same_secret(&ticket) {
            panic!("mismatch");
        }
        assert_label(&format!("{ticket:?}"), "Ticket", ticket.len());
        assert_label(&format!("{ticket}"), "Ticket", ticket.len());
        let again = match pairing.redeem(&first, now) {
            Err(err) => err,
            Ok(_) => panic!("mismatch"),
        };
        assert_eq!(again.as_str(), "already used");
    }

    #[test]
    fn consume_ticket_once_then_already_used() {
        let plain_code = "code-plain-c1".to_string();
        let plain_ticket = "ticket-plain-c1".to_string();
        let mut pairing = pairing(&plain_code, &plain_ticket, Duration::from_secs(20));
        let now = at(7_000);
        let code = pairing.issue(now, Duration::from_secs(30));
        let ticket = match pairing.redeem(&code, now) {
            Ok(ticket) => ticket,
            Err(_) => panic!("mismatch"),
        };
        if ticket.as_wire() != plain_ticket {
            panic!("mismatch");
        }
        match pairing.consume_ticket(&plain_ticket, now) {
            Ok(scope) => assert_eq!(scope, TokenScope::Write),
            Err(_) => panic!("mismatch"),
        }
        assert_eq!(pairing.ticket_count(), 1);
        assert_eq!(pairing.ticket_expiry(&ticket), None);
        match pairing.consume_ticket(&plain_ticket, now) {
            Err(err) => assert_eq!(err.as_str(), "already used"),
            Ok(_) => panic!("mismatch"),
        }
        assert_eq!(pairing.ticket_count(), 1);
    }

    #[test]
    fn consume_ticket_expired_unknown_and_empty() {
        let plain_code = "code-plain-c2".to_string();
        let plain_ticket = "ticket-plain-c2".to_string();
        let ticket_ttl = Duration::from_secs(20);
        let mut pairing = pairing(&plain_code, &plain_ticket, ticket_ttl);
        let now = at(8_000);
        let code = pairing.issue(now, Duration::from_secs(60));
        let ticket = match pairing.redeem(&code, now) {
            Ok(ticket) => ticket,
            Err(_) => panic!("mismatch"),
        };
        let at_expiry = now + ticket_ttl;
        match pairing.consume_ticket(&plain_ticket, at_expiry) {
            Err(err) => assert_eq!(err.as_str(), "expired"),
            Ok(_) => panic!("mismatch"),
        }
        match pairing.consume_ticket(&plain_ticket, at_expiry + Duration::from_secs(1)) {
            Err(err) => assert_eq!(err.as_str(), "expired"),
            Ok(_) => panic!("mismatch"),
        }
        assert_eq!(pairing.ticket_expiry(&ticket), Some(at_expiry));
        assert_eq!(pairing.ticket_count(), 1);
        match pairing.consume_ticket("ticket-plain-missing", now) {
            Err(err) => assert_eq!(err.as_str(), "not found"),
            Ok(_) => panic!("mismatch"),
        }
        match pairing.consume_ticket("", now) {
            Err(err) => {
                assert_eq!(err.as_str(), "not found");
                assert_eq!(format!("{err}"), "not found");
            }
            Ok(_) => panic!("mismatch"),
        }
        assert_eq!(pairing.ticket_count(), 1);
    }

    #[test]
    fn relay_claim_and_pair_share_one_use() {
        let now = at(1_000);
        let mut pairing = Pairing::new(OsIssuer, Duration::from_secs(30));
        let relay_first = pairing.issue(now, Duration::from_secs(30));
        assert_eq!(pairing.claim_for_relay(&relay_first, now), Ok(()));
        assert!(matches!(
            pairing.redeem(&relay_first, now),
            Err(RedeemError::AlreadyUsed)
        ));
        assert!(matches!(
            pairing.redeem_access(&relay_first, now, TokenScope::Read, Duration::from_secs(60)),
            Err(RedeemError::AlreadyUsed)
        ));
        assert_eq!(
            pairing.claim_for_relay(&relay_first, now),
            Err(RedeemError::AlreadyUsed)
        );

        let pair_first = pairing.issue(now, Duration::from_secs(30));
        assert!(pairing.redeem(&pair_first, now).is_ok());
        assert_eq!(
            pairing.claim_for_relay(&pair_first, now),
            Err(RedeemError::AlreadyUsed)
        );

        let late = pairing.issue(now, Duration::from_secs(1));
        assert_eq!(
            pairing.claim_for_relay(&late, at(2_000)),
            Err(RedeemError::Expired)
        );
        let unknown = OsIssuer.code();
        assert_eq!(
            pairing.claim_for_relay(&unknown, now),
            Err(RedeemError::NotFound)
        );
    }

    #[test]
    fn redeem_access_is_reusable_and_scoped() {
        let plain_code = "code-plain-access".to_string();
        let plain_ticket = "ticket-plain-access".to_string();
        let mut pairing = pairing(&plain_code, &plain_ticket, Duration::from_secs(20));
        let now = at(9_000);
        let code = pairing.issue(now, Duration::from_secs(60));
        let ticket = match pairing.redeem_access(
            &code,
            now,
            TokenScope::Read,
            Duration::from_secs(3600),
        ) {
            Ok(ticket) => ticket,
            Err(_) => panic!("mismatch"),
        };
        assert_eq!(
            pairing.inspect_ticket(ticket.as_wire(), now),
            Ok(TokenScope::Read)
        );
        assert_eq!(
            pairing.inspect_ticket(ticket.as_wire(), now + Duration::from_secs(10)),
            Ok(TokenScope::Read)
        );
        match pairing.consume_ticket(ticket.as_wire(), now) {
            Err(err) => assert_eq!(err.as_str(), "not found"),
            Ok(_) => panic!("mismatch"),
        }
        assert_eq!(
            pairing.inspect_ticket(ticket.as_wire(), now),
            Ok(TokenScope::Read)
        );
        match pairing.inspect_ticket(ticket.as_wire(), now + Duration::from_secs(3600)) {
            Err(err) => assert_eq!(err.as_str(), "expired"),
            Ok(_) => panic!("mismatch"),
        }
    }

    #[test]
    fn one_shot_ticket_is_not_reusable() {
        let plain_code = "code-plain-oneshot".to_string();
        let plain_ticket = "ticket-plain-oneshot".to_string();
        let mut pairing = pairing(&plain_code, &plain_ticket, Duration::from_secs(20));
        let now = at(10_000);
        let code = pairing.issue(now, Duration::from_secs(60));
        let ticket = match pairing.redeem(&code, now) {
            Ok(ticket) => ticket,
            Err(_) => panic!("mismatch"),
        };
        match pairing.inspect_ticket(ticket.as_wire(), now) {
            Err(err) => assert_eq!(err.as_str(), "not found"),
            Ok(_) => panic!("mismatch"),
        }
        assert_eq!(
            pairing.consume_ticket(ticket.as_wire(), now),
            Ok(TokenScope::Write)
        );
    }
}
