//! 子プロセスをホストのまま起動するか、Windows ホストから WSL2 ディストロの中で起動するか。
//!
//! `StartParams.cwd` はロケーション自身のパス形式で表す。WSL なら Linux の絶対パス。
//! クライアントが渡した Windows パス、`\\wsl$\` / `\\wsl.localhost\` の UNC、Linux パスは
//! `to_location_path` でその形式に揃える。
//!
//! 根拠にした事実:
//!
//! - `wsl.exe -d`（`--distribution`）でディストロを選ぶ。`wsl.exe -l -v`
//!   （`--list --verbose`）はインストール済みディストロの状態と WSL の版（1 または 2）を出す。
//!   <https://learn.microsoft.com/en-us/windows/wsl/basic-commands>
//! - 同ページは完全なフラグ一覧を `wsl --help` に委ねている。その本文（公式リソース
//!   `MessageWslUsage`）では `--exec, -e <CommandLine>` は既定の Linux シェルを使わずに
//!   コマンドを実行し、`--cd <Directory>` は `~` を Linux のホーム、`/` で始まる値を Linux の
//!   絶対パス、それ以外を Windows の絶対パスとして扱う。`-d, --distribution <DistroName>` は
//!   ディストロを指定する。
//!   <https://github.com/microsoft/WSL/blob/master/localization/strings/en-US/Resources.resw>
//! - `WslClient.cpp` の `ChangeDirectory` は、先頭が `/` または `~` のときだけ Linux の作業
//!   ディレクトリにする。それ以外は Windows 側の `SetCurrentDirectoryW` であり、Linux の cwd
//!   にはならない。`--exec` は残りのコマンドラインを `CommandLineToArgvW` で argv に分け、
//!   シェル文字列にはしない。`--exec` なしの非空コマンドはシェルにまとめて渡る。空のコマンドは
//!   ログインシェル `-bash` で、`--exec` はログインを外す（`SetExecMode` が `Login = false`）。
//!   <https://github.com/microsoft/WSL/blob/master/src/windows/common/WslClient.cpp>
//! - そのため Windows 上の WSL 起動は `wsl.exe -d <distro> [--cd <linux cwd>] --exec bash -lc
//!   'exec "$0" "$@"' [env K=V ...] <program> <args...>` にする。`--exec` で Windows 側の
//!   シェル引用を避ける。`bash -l` はプロファイルを読むので、nvm や `~/.local/bin` に入れた
//!   CLI が PATH に残る。スクリプトは固定文字列で、利用者の値はすべて独立した argv である。
//!   通常の環境変数は `env K=V`、MCP の秘密値は `WSLENV` で渡す。`WSLENV` は Windows と WSL の共有変数で、
//!   パス翻訳フラグを伴う。
//!   <https://learn.microsoft.com/en-us/windows/wsl/filesystems>
//! - `[automount] root` の既定は `/mnt/`。`C:\` は `/mnt/c/` に載る。`root` を `/windir/` に
//!   変えると `C:\` は `/windir/c`、`root = /` なら `/c` になる。設定例の UNC は
//!   `\\wsl.localhost\Ubuntu-20.04\etc\wsl.conf`。
//!   <https://learn.microsoft.com/en-us/windows/wsl/wsl-config>
//! - Windows の `C:\Users\...` は WSL では `/mnt/c/Users/...`。Linux ホームのファイルは
//!   Windows から `\\wsl$\<Distro>\home\...` で見る。エクスプローラの入口は `\\wsl$`。
//!   <https://learn.microsoft.com/en-us/windows/wsl/filesystems>
//!   開発環境の案内では Linux 側の置き場所を `\\wsl$\<DistroName>\home\<UserName>\Project` と
//!   書いている。<https://learn.microsoft.com/en-us/windows/wsl/setup/environment>
//!   FAQ のマウント点は `/mnt/<drive letter>/` で、`cd /mnt/c` が `c:\` に対応する。
//!   <https://learn.microsoft.com/en-us/windows/wsl/faq>
//! - `wsl.exe -l` の標準出力は既定で UTF-16 である。0.64.0 以降、`WSL_UTF8=1` で UTF-8 に
//!   できるが、既存の呼び出しが UTF-16 に依存するため既定は変わっていない。上の Learn
//!   ページにはエンコーディングの記述がない。
//!   <https://github.com/microsoft/WSL/issues/4607>
//! - `-l -v` の見出しはローカライズされたリソース（`WSL_LIST_HEADER_NAME` /
//!   `STATE` / `VERSION`）なので文言では判定しない。最初の非空行を捨て、右端を VERSION、
//!   その一つ前を STATE、残りを NAME とする。NAME に空白は含まれない。既定ディストロは
//!   行頭の `*`。ソースが出す状態は Running、Stopped、Installing、Uninstalling、
//!   Converting、Exporting、Compacting。書式の改行は `\n` で、取り込みには CRLF もある。
//!   両方を受ける。
//!
//! ディストロ一覧、ホーム、PATH、実行ファイルの照会は `capture_wsl` を使う。
//! Unix ホストでは一覧は空、ホーム取得は `Unsupported`、WSL 内の探索は `None`。
//! アダプタは子プロセスを `build_launch` の `LaunchSpec` だけから作る。プログラム名は
//! 引数であり、シェル文字列に混ぜない。
//!
//! Windows ホストからの検出は `wsl.exe -l -q`（UTF-16LE）でディストロ名を取り、
//! 各ディストロで公式 CLI の場所を PATH ごとにまとめて調べる。
//! セッションログの UNC は `\\wsl.localhost\<distro>\home\<user>\...`。

use std::path::{Path, PathBuf};
#[cfg(any(windows, all(test, target_os = "linux")))]
use std::collections::HashMap;
#[cfg(any(windows, all(test, target_os = "linux")))]
use std::sync::{Arc, Mutex};
#[cfg(windows)]
use std::sync::OnceLock;
use std::time::Duration;
#[cfg(any(windows, test))]
use std::time::Instant;

use serde::{Deserialize, Serialize};

/// `bash -lc` に渡す固定スクリプト。利用者の値は後続の argv であり、この文字列には混ぜない。
const LOGIN_EXEC: &str = r#"exec "$0" "$@""#;
#[cfg(any(windows, all(test, target_os = "linux")))]
const LOGIN_PATH_SCRIPT: &str = r#"
shell=$(getent passwd "$(id -un)" | cut -d: -f7)
[ -n "$shell" ] || shell=/bin/sh
if [ "$1" = non_interactive ]; then
    # Capture the user's login PATH first, then append common install locations.
    path=$("$shell" -lc 'exec /bin/sh -c '"'"'printf "\n__HISYOCODE_PATH__%s\n" "$PATH"'"'"'' </dev/null) || exit $?
    path=$(printf '%s\n' "$path" | sed -n 's/^__HISYOCODE_PATH__//p' | tail -n 1)
    [ -n "$path" ] || exit 1
    for dir in "$HOME/.local/bin" "$HOME/.cargo/bin" "$HOME/bin" /usr/local/bin "$HOME/.npm-global/bin"; do
        [ -d "$dir" ] || continue
        case ":$path:" in *":$dir:"*) ;; *) path="$path:$dir";; esac
    done
    printf '\n__HISYOCODE_PATH__%s\n' "$path"
    exit 0
fi
if [ "$1" = tty ]; then
    exec env HISYOCODE_LOGIN_SHELL="$shell" SHELL=/bin/sh TERM=dumb timeout -k 1s 4s \
        script -qec 'exec "$HISYOCODE_LOGIN_SHELL" -lic '"'"'printf "\n__HISYOCODE_PATH__%s\n" "$PATH"'"'"'' \
        /dev/null </dev/null
fi
exec "$shell" -lic 'printf "\n__HISYOCODE_PATH__%s\n" "$PATH"' </dev/null
"#;

#[cfg(windows)]
const WSL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// メモリが断片化した WSL は Windows との接続を開けず、30 秒後にその `wsl.exe` を落とす。
/// その間は後から起動した `wsl.exe` も待たされるので、先の 1 本と自分の分を待てる長さにする。
const WSL_CONNECT_TIMEOUT: Duration = Duration::from_secs(75);
#[cfg(any(windows, test))]
const WSL_CONNECT_LOST_AFTER: Duration = Duration::from_secs(20);
/// コマンドの前に標準出力へ書く 1 バイト。届けば WSL につながっている。
#[cfg(any(windows, test))]
const WSL_CONNECTED: u8 = 0x1e;
#[cfg(any(windows, test))]
const WSL_CONNECTED_EXEC: &str = r#"printf '\036'; exec "$@""#;

/// `wsl.exe` がコマンドを始めないまま終わったとき、接続待ちで落とされたとみなせるか。
#[cfg(any(windows, test))]
pub(super) fn wsl_connection_lost(elapsed: Duration) -> bool {
    (WSL_CONNECT_LOST_AFTER..WSL_CONNECT_TIMEOUT).contains(&elapsed)
}

/// 起動を始めてから `elapsed` たった時点で、次の `wsl.exe` の接続を待つ長さ。
pub(super) fn wsl_connect_budget(elapsed: Duration) -> Duration {
    WSL_CONNECT_TIMEOUT.saturating_sub(elapsed).max(Duration::from_secs(30))
}

/// 接続の合図を付けた引数。`--exec` のない照会は WSL の中へつながないので `None`。
#[cfg(any(windows, test))]
fn wsl_connected_args(args: &[String]) -> Option<Vec<String>> {
    let exec = args.iter().position(|arg| arg == "--exec")?;
    let mut args = args.to_vec();
    args.splice(exec + 1..exec + 1, ["/bin/sh", "-c", WSL_CONNECTED_EXEC, "hisyocode"].map(str::to_owned));
    Some(args)
}

/// 合図までを捨てて残りを読む。合図がなければ全部を返す。
#[cfg(any(windows, test))]
fn read_after_connected(mut pipe: impl std::io::Read, connected: impl FnOnce()) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut byte = [0];
    while matches!(pipe.read(&mut byte), Ok(1)) {
        if byte[0] == WSL_CONNECTED {
            bytes.clear();
            connected();
            let _ = pipe.read_to_end(&mut bytes);
            break;
        }
        bytes.push(byte[0]);
    }
    bytes
}

/// サーバープロセスが動いている OS。本番は `current`、テストは両方を渡す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostOs {
    Windows,
    Unix,
}

impl HostOs {
    pub fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else {
            Self::Unix
        }
    }
}

/// 子プロセスの場所。JSON は `AgentEvent` と同じタグ形式。省略時は `Native`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Location {
    Native,
    Wsl { distro: String },
}

impl Default for Location {
    fn default() -> Self {
        Self::Native
    }
}

/// `[automount] root`。既定は `/mnt/`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WslPathCfg {
    pub mount_root: String,
}

impl Default for WslPathCfg {
    fn default() -> Self {
        Self {
            mount_root: "/mnt/".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathError {
    Empty,
    Relative,
    Nul,
    NotWslUnc,
    OtherDistro,
    EscapesRoot,
    BadMount,
    NotNative,
}

impl std::fmt::Display for PathError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "empty path"),
            Self::Relative => write!(f, "relative path"),
            Self::Nul => write!(f, "path contains nul"),
            Self::NotWslUnc => write!(f, "unc path is not a wsl path"),
            Self::OtherDistro => write!(f, "unc path is a different distro"),
            Self::EscapesRoot => write!(f, "path escapes root"),
            Self::BadMount => write!(f, "invalid automount root"),
            Self::NotNative => write!(f, "path is not native to this host"),
        }
    }
}

impl std::error::Error for PathError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocationError {
    WslNeedsWindowsHost,
    InvalidDistro,
    InvalidProgram,
    InvalidEnvKey,
    Unsupported,
    Timeout,
    Spawn(String),
    Path(PathError),
}

impl std::fmt::Display for LocationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WslNeedsWindowsHost => write!(f, "wsl location needs a windows host"),
            Self::InvalidDistro => write!(f, "invalid distro name"),
            Self::InvalidProgram => write!(f, "invalid program name"),
            Self::InvalidEnvKey => write!(f, "invalid env key"),
            Self::Unsupported => write!(f, "unsupported on this host"),
            Self::Timeout => write!(f, "wsl.exe timed out"),
            Self::Spawn(message) => write!(f, "wsl.exe: {message}"),
            Self::Path(err) => write!(f, "path: {err}"),
        }
    }
}

impl std::error::Error for LocationError {}

impl From<PathError> for LocationError {
    fn from(err: PathError) -> Self {
        Self::Path(err)
    }
}

/// ディストロ名が `wsl.exe -d` の値として安全か。空、NUL、先頭の `-`、空白、制御文字を拒む。
pub fn validate_distro(name: &str) -> Result<(), LocationError> {
    if name.is_empty() || name.starts_with('-') || name.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(LocationError::InvalidDistro);
    }
    Ok(())
}

/// `command -v` に渡すプログラム名。パス区切りとシェル文字は拒む。
pub fn validate_program(name: &str) -> Result<(), LocationError> {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() || c == '_' => {}
        _ => return Err(LocationError::InvalidProgram),
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.' || c == '+') {
        return Err(LocationError::InvalidProgram);
    }
    Ok(())
}

/// docker の内部ディストロは利用者のホームを持たない。
pub fn is_user_distro(name: &str) -> bool {
    validate_distro(name).is_ok() && !is_internal_distro(name)
}

/// `start` の前に呼ぶ。WSL は Windows ホストだけを受け付ける。
pub fn validate_location(location: &Location, host: HostOs) -> Result<(), LocationError> {
    match location {
        Location::Native => Ok(()),
        Location::Wsl { distro } => {
            validate_distro(distro)?;
            if host != HostOs::Windows {
                return Err(LocationError::WslNeedsWindowsHost);
            }
            Ok(())
        }
    }
}

enum Parsed {
    Linux(Vec<String>),
    Drive { letter: char, parts: Vec<String> },
    Unc { distro: String, parts: Vec<String> },
}

fn normalize_parts(raw: impl IntoIterator<Item = String>) -> Result<Vec<String>, PathError> {
    let mut out = Vec::new();
    for part in raw {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            if out.pop().is_none() {
                return Err(PathError::EscapesRoot);
            }
            continue;
        }
        out.push(part);
    }
    Ok(out)
}

fn split_both(raw: &str) -> Vec<String> {
    raw.split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

fn parse_input(raw: &str) -> Result<Parsed, PathError> {
    if raw.is_empty() {
        return Err(PathError::Empty);
    }
    if raw.contains('\0') {
        return Err(PathError::Nul);
    }
    let unc = raw.starts_with(r"\\") || raw.starts_with("//");
    if unc {
        let parts = split_both(raw);
        if parts.len() < 2 {
            return Err(PathError::NotWslUnc);
        }
        let server = &parts[0];
        if !server.eq_ignore_ascii_case("wsl$") && !server.eq_ignore_ascii_case("wsl.localhost") {
            return Err(PathError::NotWslUnc);
        }
        let distro = parts[1].clone();
        let rest = normalize_parts(parts.into_iter().skip(2))?;
        return Ok(Parsed::Unc { distro, parts: rest });
    }
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let rest = &raw[2..];
        if rest.is_empty() || !(rest.starts_with('/') || rest.starts_with('\\')) {
            return Err(PathError::Relative);
        }
        let letter = (bytes[0] as char).to_ascii_uppercase();
        let parts = normalize_parts(split_both(rest))?;
        return Ok(Parsed::Drive { letter, parts });
    }
    if raw.starts_with('/') {
        let parts = normalize_parts(raw.split('/').filter(|part| !part.is_empty()).map(str::to_string))?;
        return Ok(Parsed::Linux(parts));
    }
    Err(PathError::Relative)
}

fn mount_parts(cfg: &WslPathCfg) -> Result<Vec<String>, PathError> {
    if cfg.mount_root.is_empty() || cfg.mount_root.contains('\0') || !cfg.mount_root.starts_with('/') {
        return Err(PathError::BadMount);
    }
    normalize_parts(
        cfg.mount_root
            .split('/')
            .filter(|part| !part.is_empty())
            .map(str::to_string),
    )
}

fn format_linux(parts: &[String]) -> String {
    if parts.is_empty() {
        return "/".to_string();
    }
    let mut out = String::new();
    for part in parts {
        out.push('/');
        out.push_str(part);
    }
    out
}

fn format_windows(letter: char, parts: &[String]) -> String {
    if parts.is_empty() {
        return format!("{letter}:\\");
    }
    let mut out = format!("{letter}:");
    for part in parts {
        out.push('\\');
        out.push_str(part);
    }
    out
}

fn format_unc(distro: &str, parts: &[String]) -> String {
    let mut out = format!(r"\\wsl.localhost\{distro}");
    for part in parts {
        out.push('\\');
        out.push_str(part);
    }
    out
}

fn format_mounted(cfg: &WslPathCfg, letter: char, parts: &[String]) -> Result<String, PathError> {
    let mut all = mount_parts(cfg)?;
    all.push(letter.to_ascii_lowercase().to_string());
    all.extend(parts.iter().cloned());
    Ok(format_linux(&all))
}

fn split_mounted<'a>(parts: &'a [String], mount: &[String]) -> Option<(char, &'a [String])> {
    if parts.len() < mount.len() + 1 || parts[..mount.len()] != mount[..] {
        return None;
    }
    let drive = &parts[mount.len()];
    let mut chars = drive.chars();
    let letter = chars.next()?;
    if chars.next().is_some() || !letter.is_ascii_alphabetic() {
        return None;
    }
    Some((letter.to_ascii_uppercase(), &parts[mount.len() + 1..]))
}

/// そのロケーションのプロセスに渡す cwd。
/// WSL は Linux 絶対パス。`C:\` は `/mnt/<drive>`、`\\wsl$\` と `\\wsl.localhost\` は `/...`。
/// Native は渡された文字列のまま。
pub fn location_cwd(raw: &str, location: &Location, host: HostOs) -> Result<String, LocationError> {
    match location {
        Location::Native => Ok(raw.to_string()),
        Location::Wsl { .. } => {
            if host != HostOs::Windows {
                return Err(LocationError::WslNeedsWindowsHost);
            }
            Ok(to_location_path(raw, location, host, &WslPathCfg::default())?)
        }
    }
}

/// Linux パスを Windows から開ける形にする。`/mnt/c/...` は `C:\...`、それ以外は UNC。
pub fn windows_view(linux: &str, distro: &str) -> Result<String, PathError> {
    to_windows_view(linux, distro, &WslPathCfg::default())
}

pub(crate) fn wsl_unc(linux: &str, distro: &str) -> Result<String, PathError> {
    let Parsed::Linux(parts) = parse_input(linux)? else {
        return Err(PathError::Relative);
    };
    Ok(format_unc(distro, &parts))
}

/// クライアントが渡したパスを、ロケーション自身の形式にする。
///
/// WSL の結果は Linux の絶対パス。Windows 上の Native はドライブパスか
/// `\\wsl.localhost\` の UNC。Unix 上の Native は Linux パス。
pub fn to_location_path(
    input: &str,
    location: &Location,
    host: HostOs,
    cfg: &WslPathCfg,
) -> Result<String, PathError> {
    let parsed = parse_input(input)?;
    match location {
        Location::Wsl { distro } => match parsed {
            Parsed::Linux(parts) => Ok(format_linux(&parts)),
            Parsed::Drive { letter, parts } => format_mounted(cfg, letter, &parts),
            Parsed::Unc {
                distro: path_distro,
                parts,
            } => {
                if !path_distro.eq_ignore_ascii_case(distro) {
                    return Err(PathError::OtherDistro);
                }
                Ok(format_linux(&parts))
            }
        },
        Location::Native => match host {
            HostOs::Unix => match parsed {
                Parsed::Linux(parts) => Ok(format_linux(&parts)),
                Parsed::Drive { .. } | Parsed::Unc { .. } => Err(PathError::NotNative),
            },
            HostOs::Windows => match parsed {
                Parsed::Drive { letter, parts } => Ok(format_windows(letter, &parts)),
                Parsed::Unc { distro, parts } => Ok(format_unc(&distro, &parts)),
                Parsed::Linux(parts) => {
                    let mount = mount_parts(cfg)?;
                    match split_mounted(&parts, &mount) {
                        Some((letter, rest)) => Ok(format_windows(letter, rest)),
                        None => Err(PathError::NotNative),
                    }
                }
            },
        },
    }
}

/// Linux パスを Windows ホストから見た形にする。ドライブ配下は `C:\...`、それ以外は
/// `\\wsl.localhost\<distro>\...`。
fn to_windows_view(linux: &str, distro: &str, cfg: &WslPathCfg) -> Result<String, PathError> {
    let Parsed::Linux(parts) = parse_input(linux)? else {
        return Err(PathError::Relative);
    };
    let mount = mount_parts(cfg)?;
    if let Some((letter, rest)) = split_mounted(&parts, &mount) {
        return Ok(format_windows(letter, rest));
    }
    Ok(format_unc(distro, &parts))
}

/// `\\wsl$\` と `\\wsl.localhost\` を `(distro, Linux 絶対パス)` にする。
/// ドライブパスと Linux パスは `None`。
pub fn unc_linux(path: &str) -> Option<(String, String)> {
    match parse_input(path).ok()? {
        Parsed::Unc { distro, parts } => Some((distro, format_linux(&parts))),
        Parsed::Linux(_) | Parsed::Drive { .. } => None,
    }
}

/// `~/...` を WSL ホーム UNC の下に足す。区切りは `\`。
pub fn under_home(home_unc: &str, spec: &str) -> Option<String> {
    let rest = spec.strip_prefix("~/")?;
    if rest.is_empty() || rest.contains('\0') {
        return None;
    }
    let home = home_unc.trim_end_matches(['\\', '/']);
    if home.is_empty() {
        return None;
    }
    let rest = rest.replace('/', "\\");
    Some(format!("{home}\\{rest}"))
}

/// ロケーション形式のコマンド。WSL の `cwd` は `build_launch` が Linux パスへ揃える。
#[derive(Clone, PartialEq, Eq)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub env: Vec<(String, String)>,
}

/// `std::process::Command` に載せる起動。WSL の Linux cwd は `--cd` の引数であり、
/// Windows プロセスの cwd には入れない。
#[derive(Clone, PartialEq, Eq)]
pub struct LaunchSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
}

impl std::fmt::Debug for CommandSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandSpec").field("program", &self.program).field("args", &self.args)
            .field("cwd", &self.cwd).field("env_count", &self.env.len()).finish()
    }
}

impl std::fmt::Debug for LaunchSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchSpec").field("program", &self.program).field("arg_count", &self.args.len())
            .field("cwd", &self.cwd).field("env_count", &self.env.len()).finish()
    }
}

fn valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn linux_cwd(cwd: &str) -> Result<String, PathError> {
    match parse_input(cwd)? {
        Parsed::Linux(parts) => Ok(format_linux(&parts)),
        Parsed::Drive { .. } | Parsed::Unc { .. } => Err(PathError::Relative),
    }
}

/// Native はそのまま返す。Windows 上の WSL は `wsl.exe --exec bash -lc` の argv にする。
/// Unix ホストの WSL は `WslNeedsWindowsHost`。
pub fn build_launch(location: &Location, spec: &CommandSpec, host: HostOs) -> Result<LaunchSpec, LocationError> {
    match location {
        Location::Native => Ok(LaunchSpec {
            program: spec.program.clone(),
            args: spec.args.clone(),
            cwd: spec.cwd.as_ref().map(PathBuf::from),
            env: spec.env.clone(),
        }),
        Location::Wsl { distro } => {
            validate_distro(distro)?;
            if host != HostOs::Windows {
                return Err(LocationError::WslNeedsWindowsHost);
            }
            if spec.env.iter().any(|(key, _)| !valid_env_key(key)) {
                return Err(LocationError::InvalidEnvKey);
            }
            let mut args = Vec::with_capacity(8 + spec.env.len() + spec.args.len());
            args.push("-d".to_string());
            args.push(distro.clone());
            if let Some(cwd) = &spec.cwd {
                args.push("--cd".to_string());
                args.push(location_cwd(cwd, location, host)?);
            }
            args.push("--exec".to_string());
            args.push("bash".to_string());
            args.push("-lc".to_string());
            args.push(LOGIN_EXEC.to_string());
            let private = |key: &str| {
                key.starts_with(crate::mcp_selection::managed::ENV_PREFIX)
                    || key == crate::mcp_selection::HISYOCODE_TOKEN_ENV
            };
            let ordinary = || spec.env.iter().filter(|(key, _)| !private(key));
            if ordinary().next().is_some() {
                args.push("env".to_string());
                for (key, value) in ordinary() {
                    args.push(format!("{key}={value}"));
                }
            }
            args.push(spec.program.clone());
            args.extend(spec.args.iter().cloned());
            let mut env: Vec<_> = spec.env.iter().filter(|(key, _)| !key.eq_ignore_ascii_case("PATH")).cloned().collect();
            let names: Vec<_> = spec.env.iter().filter(|(key, _)| private(key)).map(|(key, _)| key.as_str()).collect();
            if !names.is_empty() {
                // WSLENV keeps credentials out of the Windows and Linux command lines.
                let mut shared = std::env::var("WSLENV").unwrap_or_default();
                if !shared.is_empty() { shared.push(':'); }
                shared.push_str(&names.iter().map(|key| format!("{key}/u")).collect::<Vec<_>>().join(":"));
                env.push(("WSLENV".into(), shared));
            }
            Ok(LaunchSpec {
                program: "wsl.exe".to_string(),
                args,
                cwd: None,
                env,
            })
        }
    }
}

/// bash へ渡すスクリプトから CR を除く。CRLF でチェックアウトされた埋め込み元でも `shift\r` のような壊れ方をしない。
pub(super) fn bash_script(text: &str) -> String {
    text.replace('\r', "")
}

/// Add the lifetime monitor after the login shell has resolved PATH and before the agent.
#[cfg(any(windows, test))]
pub(super) fn wsl_agent_launch(
    spec: &LaunchSpec, watcher: &str, previous: Option<&super::session_lease::ProcessIdentity>,
) -> Result<LaunchSpec, LocationError> {
    const ISOLATE: &str = r#"exec setsid --wait bash -p -c "$1" hisyocode-agent "$PPID" linux "${@:2}""#;
    let mut launch = spec.clone();
    let Some(index) = launch.args.iter().position(|arg| arg == LOGIN_EXEC) else {
        return Err(LocationError::InvalidProgram);
    };
    let mut args = vec!["bash".into(), "-c".into(), ISOLATE.into(), "hisyocode-agent".into()];
    if let Some(previous) = previous {
        // $1 and $2 are the owner and platform supplied by ISOLATE. Keep process
        // identities and the provider command in argv, outside the shell program.
        let guarded = format!(r#"reap_previous() (
{}
)
result=$(reap_previous "$3" "$4" "") || exit 125
printf '__hisyocode_reaped__ %s\n' "$result"
set -- "$1" "$2" "${{@:5}}"
{watcher}"#, include_str!("reap_agent.bash"));
        args.extend([bash_script(&guarded), previous.pid.to_string(), previous.started.clone()]);
    } else {
        args.push(bash_script(watcher));
    }
    launch.args.splice(index + 1..index + 1, args);
    Ok(launch)
}

#[cfg(test)]
#[test]
fn wsl_agent_monitor_preserves_login_cwd_env_and_argv() {
    let location = Location::Wsl { distro: "Ubuntu".into() };
    let spec = build_launch(&location, &CommandSpec {
        program: "/home/user/agent".into(),
        args: vec!["--resume".into(), "id with spaces; $(false)".into()],
        cwd: Some("/home/user/project space".into()),
        env: vec![("PATH".into(), "/home/user/bin:/usr/bin".into())],
    }, HostOs::Windows).unwrap();
    let launch = wsl_agent_launch(&spec, "monitor script", None).unwrap();
    assert_eq!(launch.program, "wsl.exe");
    assert_eq!(&launch.args[..8], &spec.args[..8]);
    assert_eq!(&launch.args[8..10], ["bash", "-c"]);
    assert!(launch.args[10].contains("setsid --wait"));
    assert_eq!(launch.args[11], "hisyocode-agent");
    assert_eq!(launch.args[12], "monitor script");
    assert_eq!(&launch.args[13..], &spec.args[8..]);
    assert_eq!(launch.cwd, spec.cwd);
    assert_eq!(launch.env, spec.env);
}

#[cfg(test)]
#[test]
fn wsl_agent_launch_strips_cr_from_watcher() {
    let location = Location::Wsl { distro: "Ubuntu".into() };
    let spec = build_launch(&location, &CommandSpec {
        program: "/home/user/agent".into(),
        args: Vec::new(),
        cwd: None,
        env: Vec::new(),
    }, HostOs::Windows).unwrap();
    let crlf = include_str!("watch_agent.bash").replace('\n', "\r\n");
    for watcher in ["shift\r\nf() {\r\n:\r\n}\r\n", crlf.as_str()] {
        let launch = wsl_agent_launch(&spec, watcher, None).unwrap();
        assert!(launch.args.iter().all(|arg| !arg.contains('\r')));
    }
    assert!(!include_str!("watch_agent.bash").contains('\r'));
}

/// `wsl.exe -l -q`。標準出力は UTF-16LE のことがある。
pub fn quiet_distro_query() -> LaunchSpec {
    LaunchSpec {
        program: "wsl.exe".to_string(),
        args: vec!["-l".to_string(), "-q".to_string()],
        cwd: None,
        env: Vec::new(),
    }
}

/// `wsl.exe -d <distro> -- sh -lc 'command -v <program>'`。
/// プログラム名は検証済みの単語なので、スクリプトへそのまま入れる。
pub fn which_launch(distro: &str, program: &str, login_path: Option<&str>) -> Result<LaunchSpec, LocationError> {
    validate_distro(distro)?;
    validate_program(program)?;
    Ok(which_command(distro, login_path, format!("command -v {program}")))
}

fn which_command(distro: &str, login_path: Option<&str>, command: String) -> LaunchSpec {
    let args = if let Some(path) = login_path {
        vec![
            "-d".to_string(),
            distro.to_string(),
            "--exec".to_string(),
            "env".to_string(),
            format!("PATH={path}"),
            "/bin/sh".to_string(),
            "-c".to_string(),
            command,
        ]
    } else {
        vec![
            "-d".to_string(),
            distro.to_string(),
            "--exec".to_string(),
            "sh".to_string(),
            "-lc".to_string(),
            command,
        ]
    };
    LaunchSpec {
        program: "wsl.exe".to_string(),
        args,
        cwd: None,
        env: Vec::new(),
    }
}

/// 起動するエージェントに足す環境変数。端末と同じ PATH と、呼び出し元のキー。
pub(crate) fn agent_env(location: &Location) -> Result<Vec<(String, String)>, LocationError> {
    agent_env_with_mode(location, true)
}

pub(crate) fn agent_env_cached(location: &Location) -> Result<Vec<(String, String)>, LocationError> {
    agent_env_with_mode(location, false)
}

fn agent_env_with_mode(location: &Location, explicit: bool) -> Result<Vec<(String, String)>, LocationError> {
    let path = match location {
        Location::Wsl { distro } => wsl_login_path_with_mode(distro, explicit)?,
        Location::Native => crate::sys::agent_path(),
    };
    let caller = crate::mcp_selection::mcp_caller();
    Ok(path
        .map(|path| ("PATH".to_owned(), path))
        .into_iter()
        .chain(caller.map(|key| (crate::mcp_selection::CALLER_ENV.to_owned(), key)))
        .collect())
}

/// Windows ではログイン PATH と探索済みの補完パスを返す。
pub fn wsl_login_path(distro: &str) -> Option<String> {
    wsl_login_path_with_mode(distro, true).ok().flatten()
}

pub(crate) fn wsl_login_path_cached(distro: &str) -> Option<String> {
    wsl_login_path_with_mode(distro, false).ok().flatten()
}

pub(crate) fn try_wsl_login_path(distro: &str) -> Result<Option<String>, LocationError> {
    wsl_login_path_with_mode(distro, true)
}

#[cfg(windows)]
fn wsl_login_path_with_mode(distro: &str, explicit: bool) -> Result<Option<String>, LocationError> {
    let paths = WslPaths::for_distro(distro)?;
    let primary_failure_ttl = if explicit {
        Some(Duration::ZERO)
    } else {
        Some(WSL_PATH_RETRY_AFTER)
    };
    collect_wsl_login_path_result(
        paths.non_interactive(distro, primary_failure_ttl, explicit),
        |failure_ttl| paths.interactive(distro, failure_ttl, explicit).ok(),
        |probe_terminal, failure_ttl| {
            if probe_terminal {
                paths.terminal(distro, failure_ttl, explicit).ok()
            } else {
                paths.terminal.cached_success()
            }
        },
    )
}

#[cfg(not(windows))]
fn wsl_login_path_with_mode(
    _distro: &str,
    _explicit: bool,
) -> Result<Option<String>, LocationError> {
    Ok(None)
}

pub(crate) fn invalidate_failed_wsl_paths(distro: &str) {
    #[cfg(windows)]
    if let Ok(paths) = WslPaths::for_distro(distro) {
        paths.clear_failures();
    }
    #[cfg(not(windows))]
    let _ = distro;
}

#[cfg(any(windows, test))]
fn collect_wsl_login_path_result(
    primary: Result<String, LocationError>,
    interactive: impl FnOnce(Option<Duration>) -> Option<String>,
    terminal: impl FnOnce(bool, Option<Duration>) -> Option<String>,
) -> Result<Option<String>, LocationError> {
    let primary = match primary {
        Ok(path) => Some(path),
        Err(LocationError::Timeout) => return Err(LocationError::Timeout),
        Err(_) => None,
    };
    let failure_ttl = primary.is_none().then_some(WSL_PATH_RETRY_AFTER);
    let interactive = interactive(failure_ttl);
    let terminal = terminal(interactive.is_none(), failure_ttl);
    let mut paths = [interactive, terminal, primary].into_iter().flatten();
    let Some(mut path) = paths.next() else {
        return Ok(None);
    };
    for extra in paths {
        for dir in extra.split(':').filter(|dir| !dir.is_empty()) {
            if !path.split(':').any(|entry| entry == dir) {
                path.push(':');
                path.push_str(dir);
            }
        }
    }
    Ok(Some(path))
}

#[cfg(windows)]
#[derive(Default)]
struct WslPaths {
    home: WslProbe<String>,
    non_interactive: WslProbe<String>,
    interactive: WslProbe<String>,
    terminal: WslProbe<String>,
    cli: WslCliLookup,
    programs: Mutex<HashMap<String, Arc<WslProbe<Option<String>>>>>,
}

#[cfg(any(windows, all(test, target_os = "linux")))]
type CliPaths = Arc<HashMap<&'static str, String>>;

/// One Windows-to-WSL connection per distinct PATH. Missing binaries still
/// fall through to the next shell without probing it for every provider.
#[cfg(any(windows, all(test, target_os = "linux")))]
#[derive(Default)]
struct WslCliLookup {
    by_path: Mutex<HashMap<String, Arc<WslProbe<CliPaths>>>>,
}

#[cfg(any(windows, all(test, target_os = "linux")))]
impl WslCliLookup {
    fn find(
        &self, distro: &str, path: &str, program: &str,
        capture: impl FnOnce(&[String]) -> Result<Vec<u8>, LocationError>,
    ) -> Result<Option<String>, LocationError> {
        let probe = self.by_path.lock().unwrap_or_else(|err| err.into_inner())
            .entry(path.to_owned()).or_default().clone();
        let paths = probe.get(Some(WSL_PATH_RETRY_AFTER), Some(WSL_PATH_RETRY_AFTER), || {
            // /bin/sh may only inspect the first argument of command -v.
            // Keep an empty field for a missing program so later paths stay aligned.
            let mut spec = which_command(distro, Some(path), r#"for name do
    command -v "$name" || case $? in 1|127) ;; *) exit "$?" ;; esac
    printf '\000'
done"#.into());
            spec.args.push("hisyocode".into());
            spec.args.extend(crate::providers::provider_status::cli_binaries().map(str::to_owned));
            let started = Instant::now();
            let result = capture(&spec.args).and_then(|output| Self::parse(&output));
            crate::dlog::kv("wsl.cli-lookup", &[
                ("distro", distro),
                ("result", match &result {
                    Ok(_) => "ok",
                    Err(LocationError::Timeout) => "timeout",
                    Err(_) => "error",
                }),
                ("found", &result.as_ref().map_or(0, |paths| paths.len()).to_string()),
                ("elapsed_ms", &started.elapsed().as_millis().to_string()),
            ]);
            result
        })?;
        Ok(paths.get(program).cloned())
    }

    fn parse(output: &[u8]) -> Result<CliPaths, LocationError> {
        let mut fields = output.split_inclusive(|byte| *byte == 0);
        let mut found = HashMap::new();
        for name in crate::providers::provider_status::cli_binaries() {
            let field = fields.next().and_then(|part| part.strip_suffix(&[0]))
                .ok_or_else(|| LocationError::Spawn("incomplete WSL command lookup".into()))?;
            if let Some(path) = parse_command_v(field) {
                found.insert(name, path);
            }
        }
        Ok(Arc::new(found))
    }
}

#[cfg(any(windows, test))]
struct CachedProbe<T> {
    at: Instant,
    result: Result<T, LocationError>,
    background_failure: bool,
}

#[cfg(any(windows, test))]
struct WslProbe<T>(std::sync::Mutex<Option<CachedProbe<T>>>);

#[cfg(any(windows, test))]
const WSL_PATH_RETRY_AFTER: Duration = Duration::from_secs(60);
#[cfg(any(windows, test))]
const WSL_QUIET_DISTROS_TTL: Duration = Duration::from_secs(60);
#[cfg(any(windows, test))]
const WSL_DISTRO_LIST_TTL: Duration = Duration::from_secs(30);
#[cfg(any(windows, test))]
const WSL_DISTRO_FAILURE_TTL: Duration = Duration::from_secs(15);
#[cfg(any(windows, test))]
const WSL_HOME_TTL: Duration = Duration::from_secs(300);
#[cfg(any(windows, test))]
const WSL_HOME_FAILURE_TTL: Duration = Duration::from_secs(30);

#[cfg(any(windows, test))]
impl<T> WslProbe<T> {
    const fn new() -> Self {
        Self(std::sync::Mutex::new(None))
    }
}
#[cfg(any(windows, test))]
impl<T> Default for WslProbe<T> {
    fn default() -> Self {
        Self::new()
    }
}
#[cfg(any(windows, test))]
impl<T: Clone> WslProbe<T> {
    fn get(
        &self,
        success_ttl: Option<Duration>,
        failure_ttl: Option<Duration>,
        probe: impl FnOnce() -> Result<T, LocationError>,
    ) -> Result<T, LocationError> {
        self.get_with_mode(success_ttl, failure_ttl, false, probe)
    }
    fn get_with_mode(
        &self,
        success_ttl: Option<Duration>,
        failure_ttl: Option<Duration>,
        explicit: bool,
        probe: impl FnOnce() -> Result<T, LocationError>,
    ) -> Result<T, LocationError> {
        let mut cached = self.0.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(entry) = cached.as_ref() {
            if entry.result.is_ok() && success_ttl.is_none_or(|ttl| entry.at.elapsed() < ttl) {
                return entry.result.clone();
            }
            if entry.result.is_err()
                && !(explicit && entry.background_failure)
                && failure_ttl.is_none_or(|ttl| entry.at.elapsed() < ttl)
            {
                return entry.result.clone();
            }
        }
        let result = probe();
        if result.is_ok() {
            *cached = Some(CachedProbe {
                at: Instant::now(),
                result: result.clone(),
                background_failure: false,
            });
        } else if failure_ttl != Some(Duration::ZERO) {
            let keep_explicit = cached.as_ref().is_some_and(|entry| entry.result.is_err() && !entry.background_failure);
            *cached = Some(CachedProbe {
                at: Instant::now(),
                result: result.clone(),
                background_failure: !explicit && !keep_explicit,
            });
        }
        result
    }
    // Supplement an already resolved login PATH only with results that are ready.
    fn cached_success(&self) -> Option<T> {
        let cached = self.0.try_lock().ok()?;
        cached.as_ref()?.result.as_ref().ok().cloned()
    }
    fn clear_failure(&self) {
        if let Ok(mut cached) = self.0.try_lock() {
            if cached.as_ref().is_some_and(|entry| entry.result.is_err()) {
                *cached = None;
            }
        }
    }
}

#[cfg(windows)]
impl WslPaths {
    fn for_distro(distro: &str) -> Result<Arc<Self>, LocationError> {
        validate_distro(distro)?;
        static CACHE: OnceLock<Mutex<HashMap<String, Arc<WslPaths>>>> = OnceLock::new();
        let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        Ok(cache.lock().unwrap_or_else(|err| err.into_inner())
            .entry(distro.to_lowercase()).or_default().clone())
    }
    fn non_interactive(
        &self,
        distro: &str,
        failure_ttl: Option<Duration>,
        explicit: bool,
    ) -> Result<String, LocationError> {
        self.non_interactive
            .get_with_mode(None, failure_ttl, explicit, || {
                Self::probe(distro, "non_interactive")
            })
    }
    fn interactive(
        &self,
        distro: &str,
        failure_ttl: Option<Duration>,
        explicit: bool,
    ) -> Result<String, LocationError> {
        self.interactive
            .get_with_mode(None, failure_ttl, explicit, || {
                Self::probe(distro, "interactive")
            })
    }
    fn terminal(
        &self,
        distro: &str,
        failure_ttl: Option<Duration>,
        explicit: bool,
    ) -> Result<String, LocationError> {
        self.terminal
            .get_with_mode(None, failure_ttl, explicit, || Self::probe(distro, "tty"))
    }
    fn clear_failures(&self) {
        self.non_interactive.clear_failure();
        self.interactive.clear_failure();
        self.terminal.clear_failure();
    }
    fn probe(distro: &str, mode: &str) -> Result<String, LocationError> {
        let started = std::time::Instant::now();
        let result = capture_wsl_connected(&[
            "-d".into(), distro.into(), "--cd".into(), "~".into(),
            "--exec".into(), "/bin/sh".into(), "-c".into(), LOGIN_PATH_SCRIPT.into(),
            "hisyocode".into(), mode.into(),
        ], std::time::Duration::from_secs(15))
        .and_then(wsl_stdout_or_error)
        .and_then(|bytes| parse_login_path(&bytes)
            .ok_or_else(|| LocationError::Spawn("login shell did not report PATH".into())));
        crate::dlog::kv("wsl-login-path", &[
            ("distro", distro),
            ("mode", mode),
            ("result", match &result {
                Ok(_) => "ok",
                Err(LocationError::Timeout) => "timeout",
                Err(_) => "error",
            }),
            ("elapsed_ms", &started.elapsed().as_millis().to_string()),
        ]);
        result
    }
}

pub(crate) fn wsl_program_path(distro: &str, program: &str) -> Result<Option<String>, LocationError> {
    validate_distro(distro)?;
    validate_program(program)?;
    #[cfg(windows)]
    {
        let paths = WslPaths::for_distro(distro)?;
        let resolve = |check: &dyn Fn(&str) -> Result<Option<String>, LocationError>| {
            resolve_wsl_program(
                || paths.non_interactive(distro, Some(WSL_PATH_RETRY_AFTER), false),
                || paths.interactive(distro, Some(WSL_PATH_RETRY_AFTER), false),
                |failure_ttl| paths.terminal(distro, failure_ttl, false),
                check,
            )
        };
        if crate::providers::provider_status::cli_binaries().any(|name| name == program) {
            return resolve(&|path| paths.cli.find(distro, path, program, capture_wsl));
        }
        let probe = paths.programs.lock().unwrap_or_else(|err| err.into_inner())
            .entry(program.to_owned()).or_default().clone();
        let check = |path: &str| {
            let mut spec = which_launch(distro, program, Some(path))?;
            if let Some(script) = spec.args.last_mut() {
                script.push_str(r#"; status=$?; case "$status" in 1|127) exit 0;; *) exit "$status";; esac"#);
            }
            Ok::<_, LocationError>(parse_command_v(&capture_wsl(&spec.args)?))
        };
        probe.get(Some(WSL_PATH_RETRY_AFTER), Some(WSL_PATH_RETRY_AFTER), || resolve(&check))
    }
    #[cfg(not(windows))]
    {
        Err(LocationError::Unsupported)
    }
}

#[cfg(any(windows, test))]
fn resolve_wsl_program(
    non_interactive: impl FnOnce() -> Result<String, LocationError>,
    interactive: impl FnOnce() -> Result<String, LocationError>,
    terminal: impl FnOnce(Option<Duration>) -> Result<String, LocationError>,
    check: impl Fn(&str) -> Result<Option<String>, LocationError>,
) -> Result<Option<String>, LocationError> {
    let primary = match non_interactive() {
        Ok(path) => Some(path),
        Err(LocationError::Timeout) => return Err(LocationError::Timeout),
        Err(_) => None,
    };
    if let Some(path) = primary.as_deref() {
        if let Some(found) = check(path)? {
            return Ok(Some(found));
        }
    }
    let interactive = interactive();
    if let Ok(path) = interactive.as_deref() {
        if primary.as_deref() != Some(path) {
            if let Some(found) = check(path)? {
                return Ok(Some(found));
            }
        }
    }
    // A terminal login can wait for input. Once both normal shells work, keep
    // its failure until a missing program at launch invalidates the shell probes.
    let failure_ttl = (primary.is_none() || interactive.is_err()).then_some(WSL_PATH_RETRY_AFTER);
    match terminal(failure_ttl) {
        Ok(path) if primary.as_deref() == Some(&path) || interactive.as_deref().ok() == Some(&path) => Ok(None),
        Ok(path) => check(&path),
        Err(_) => interactive.map(|_| None),
    }
}

/// ターミナル用。`wsl.exe -d <distro> --cd <linux cwd> -- bash -lc <cmdline>`。
/// `cmdline` が空ならログインシェルだけを開く。ドライブパスと UNC は Linux パスへ揃える。
pub fn wsl_shell_launch(distro: &str, cwd: &str, cmdline: &str) -> Result<LaunchSpec, LocationError> {
    validate_distro(distro)?;
    if cmdline.contains('\0') {
        return Err(LocationError::InvalidProgram);
    }
    let cwd = location_cwd(cwd, &Location::Wsl { distro: distro.to_string() }, HostOs::Windows)?;
    let mut args = vec!["-d".to_string(), distro.to_string(), "--cd".to_string(), cwd];
    if !cmdline.is_empty() {
        args.push("--exec".to_string());
        args.push("bash".to_string());
        args.push("-lc".to_string());
        args.push(cmdline.to_string());
    }
    Ok(LaunchSpec {
        program: "wsl.exe".to_string(),
        args,
        cwd: None,
        env: Vec::new(),
    })
}

/// 起動するコマンドに引数、作業フォルダ、環境変数を載せる。
pub fn apply_to_command(spec: &LaunchSpec, command: &mut std::process::Command) {
    debug_assert_eq!(command.get_program(), std::ffi::OsStr::new(&spec.program));
    command.args(&spec.args);
    if let Some(cwd) = &spec.cwd {
        command.current_dir(cwd);
    }
    for (key, value) in &spec.env {
        command.env(key, value);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DistroState {
    Running,
    Stopped,
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Distro {
    pub name: String,
    pub state: DistroState,
    pub wsl_version: Option<u8>,
    pub is_default: bool,
    pub internal: bool,
}

pub(crate) fn decode_wsl_text(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return utf16_lossy(rest);
    }
    if bytes.contains(&0) {
        return utf16_lossy(bytes);
    }
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

fn utf16_lossy(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

fn parse_state(token: &str) -> DistroState {
    if token.eq_ignore_ascii_case("Running") {
        DistroState::Running
    } else if token.eq_ignore_ascii_case("Stopped") {
        DistroState::Stopped
    } else {
        DistroState::Other(token.to_string())
    }
}

pub(crate) fn is_internal_distro(name: &str) -> bool {
    name.eq_ignore_ascii_case("docker-desktop") || name.eq_ignore_ascii_case("docker-desktop-data")
}

/// `wsl.exe -l -v` のバイト列。UTF-16LE（BOM ありなし）と UTF-8 を受ける。
/// 最初の非空行は見出しなので捨てる。STATE と VERSION は右端の二語。
pub fn parse_distro_list(bytes: &[u8]) -> Vec<Distro> {
    let text = decode_wsl_text(bytes);
    let mut lines = text.split('\n').filter_map(|line| {
        let line = line.trim_end_matches('\r').trim();
        if line.is_empty() {
            None
        } else {
            Some(line.to_string())
        }
    });
    let _header = lines.next();
    let mut out = Vec::new();
    for line in lines {
        let default = line.starts_with('*');
        let rest = if default { line[1..].trim() } else { line.as_str() };
        let tokens: Vec<&str> = rest.split_whitespace().collect();
        if tokens.len() < 3 {
            continue;
        }
        let version = tokens[tokens.len() - 1];
        let state = tokens[tokens.len() - 2];
        let name = tokens[..tokens.len() - 2].join(" ");
        if name.is_empty() {
            continue;
        }
        out.push(Distro {
            internal: is_internal_distro(&name),
            name,
            state: parse_state(state),
            wsl_version: version.parse().ok(),
            is_default: default,
        });
    }
    out
}

/// `wsl.exe -l -q` のバイト列。UTF-16LE（BOM ありなし）と UTF-8。
/// 空行と、区切りや NUL を含む行は捨てる。
pub fn parse_quiet_distros(bytes: &[u8]) -> Vec<String> {
    let text = decode_wsl_text(bytes);
    let mut out = Vec::new();
    for line in text.split(['\n', '\r']) {
        let line = line.trim().trim_matches('\u{feff}').trim_matches('\0').trim();
        if line.is_empty() || line.contains(['\\', '/', '\0']) {
            continue;
        }
        out.push(line.to_string());
    }
    out
}

/// `command -v` の標準出力。Linux の絶対パスだけを返す。
pub fn parse_command_v(bytes: &[u8]) -> Option<String> {
    let text = decode_wsl_text(bytes);
    text.lines().rev().map(str::trim).find(|line| {
        line.starts_with('/') && !line.contains('\\') && !line.chars().any(char::is_control)
    }).map(str::to_owned)
}

#[cfg(any(windows, test))]
fn parse_login_path(bytes: &[u8]) -> Option<String> {
    let text = decode_wsl_text(bytes);
    let path = text
        .split(['\r', '\n'])
        .rev()
        .filter_map(|line| line.strip_prefix("__HISYOCODE_PATH__"))
        .find(|path| path.contains('/') && !path.chars().any(char::is_control))?;
    Some(path.to_owned())
}

/// WSL の中で見つかった実行ファイル。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WslProgram {
    pub distro: String,
    pub linux_path: String,
}

impl WslProgram {
    pub fn availability_version(&self) -> String {
        format!("wsl:{}", self.distro)
    }
}

/// 指定したディストロの PATH にある実行ファイルを返す。
pub(crate) fn program_in_distro(distro: &str, program: &str) -> Result<Option<String>, LocationError> {
    wsl_program_path(distro, program)
}

#[cfg(any(windows, test))]
fn cached_quiet_distros(
    cache: &WslProbe<Vec<String>>,
    probe: impl FnOnce() -> Result<Vec<u8>, LocationError>,
) -> Result<Vec<String>, LocationError> {
    cache.get(Some(WSL_QUIET_DISTROS_TTL), Some(WSL_DISTRO_FAILURE_TTL), || {
        let bytes = probe()?;
        Ok(parse_quiet_distros(&bytes)
            .into_iter()
            .filter(|name| is_user_distro(name))
            .collect())
    })
}

#[cfg(windows)]
pub(crate) fn quiet_user_distros() -> Result<Vec<String>, LocationError> {
    static CACHE: WslProbe<Vec<String>> = WslProbe::new();
    cached_quiet_distros(&CACHE, || capture_wsl(&quiet_distro_query().args))
}

#[cfg(any(windows, test))]
fn cached_distro_list(
    cache: &WslProbe<Vec<Distro>>,
    probe: impl FnOnce() -> Result<Vec<u8>, LocationError>,
) -> Result<Vec<Distro>, LocationError> {
    cache.get(Some(WSL_DISTRO_LIST_TTL), Some(WSL_DISTRO_FAILURE_TTL), || {
        Ok(parse_distro_list(&probe()?))
    })
}

/// Windows では `wsl.exe -l -q` のあと、各ディストロで `command -v` する。
/// それ以外のホストは `None`。失敗したディストロは飛ばす。
pub fn find_program_in_wsl(program: &str) -> Option<WslProgram> {
    if validate_program(program).is_err() {
        return None;
    }
    #[cfg(windows)]
    {
        let distros = quiet_user_distros().ok()?;
        std::thread::scope(|scope| {
            let probes: Vec<_> = distros.into_iter()
                .map(|distro| scope.spawn(move || {
                    let linux_path = wsl_program_path(&distro, program).ok()??;
                    Some(WslProgram { distro, linux_path })
                }))
                .collect();
            probes.into_iter().find_map(|probe| probe.join().ok().flatten())
        })
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Windows では `wsl.exe -l -v` を 10 秒で実行する。Unix ホストは空の一覧。
pub fn list_distros(host: HostOs) -> Result<Vec<Distro>, LocationError> {
    if host != HostOs::Windows {
        return Ok(Vec::new());
    }
    #[cfg(windows)]
    {
        static CACHE: WslProbe<Vec<Distro>> = WslProbe::new();
        return cached_distro_list(&CACHE, || capture_wsl(&["-l".to_string(), "-v".to_string()]));
    }
    #[cfg(not(windows))]
    {
        Err(LocationError::Unsupported)
    }
}

/// 起動場所の選択肢。常に `Native` を先頭に置く。Windows では `wsl.exe -l -v` で得たディストロを足す。
/// Unix ホストでは `Native` だけ。
pub fn list_location_choices(host: HostOs) -> Vec<Location> {
    try_list_location_choices(host).unwrap_or_else(|_| vec![Location::Native])
}

pub fn try_list_location_choices(host: HostOs) -> Result<Vec<Location>, LocationError> {
    let mut out = vec![Location::Native];
    for distro in list_distros(host)? {
        if !distro.internal && validate_distro(&distro.name).is_ok() {
            out.push(Location::Wsl { distro: distro.name });
        }
    }
    Ok(out)
}

/// Windows では `wsl.exe -d <distro> --exec bash -lc 'printf %s "$HOME"'`。
/// Unix ホストは `Unsupported`。
pub fn wsl_home(distro: &str) -> Result<String, LocationError> {
    validate_distro(distro)?;
    #[cfg(windows)]
    {
        return wsl_home_with_failure_ttl(distro, Duration::ZERO);
    }
    #[cfg(not(windows))]
    Err(LocationError::Unsupported)
}

/// Background readers share the `wsl_home` success cache while negative-caching failures.
pub(crate) fn wsl_home_cached(distro: &str) -> Result<String, LocationError> {
    validate_distro(distro)?;
    #[cfg(windows)]
    {
        return wsl_home_with_failure_ttl(distro, WSL_HOME_FAILURE_TTL);
    }
    #[cfg(not(windows))]
    Err(LocationError::Unsupported)
}

#[cfg(windows)]
fn wsl_home_with_failure_ttl(distro: &str, failure_ttl: Duration) -> Result<String, LocationError> {
    WslPaths::for_distro(distro)?.home.get(Some(WSL_HOME_TTL), Some(failure_ttl), || {
        let bytes = capture_wsl(&[
            "-d".into(), distro.into(), "--exec".into(), "bash".into(), "-lc".into(),
            r#"printf '\0hisyocode-home\0%s\0' "$HOME""#.into(),
        ])?;
        let marker = b"\0hisyocode-home\0";
        bytes.windows(marker.len()).position(|part| part == marker)
            .and_then(|at| bytes[at + marker.len()..].split(|byte| *byte == 0).next())
            .and_then(|home| std::str::from_utf8(home).ok())
            .filter(|home| home.starts_with('/') && !home.chars().any(char::is_control))
            .map(str::to_owned)
            .ok_or_else(|| LocationError::Spawn("HOME is not a linux path".into()))
    })
}

#[cfg(windows)]
pub(crate) fn remember_wsl_home(distro: &str, home: String) {
    if let Ok(paths) = WslPaths::for_distro(distro) {
        let mut cached = paths.home.0.lock().unwrap_or_else(|err| err.into_inner());
        *cached = Some(CachedProbe { at: Instant::now(), result: Ok(home), background_failure: false });
    }
}

#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WslOutput {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

#[cfg(any(windows, test))]
pub(crate) fn wsl_error_message(output: &WslOutput) -> String {
    let stderr = decode_wsl_text(&output.stderr);
    let stderr = stderr.trim();
    let message = if !stderr.is_empty() {
        stderr.to_owned()
    } else {
        // wsl.exe writes service errors such as Wsl/Service/... to UTF-16LE stdout.
        let stdout = decode_wsl_text(&output.stdout);
        let stdout = stdout.trim();
        if !stdout.is_empty() {
            stdout.to_owned()
        } else {
            match output.code {
                Some(code) => format!("exit {code}"),
                None => "exit unknown".to_string(),
            }
        }
    };
    if message.chars().count() > 400 {
        let end = message.char_indices().nth(400).map(|(idx, _)| idx).unwrap_or(message.len());
        message[..end].to_string()
    } else {
        message
    }
}

#[cfg(any(windows, test))]
fn wsl_stdout_or_error(output: WslOutput) -> Result<Vec<u8>, LocationError> {
    if output.code == Some(0) {
        return Ok(output.stdout);
    }
    Err(LocationError::Spawn(wsl_error_message(&output)))
}

#[cfg(windows)]
pub(crate) fn capture_wsl(args: &[String]) -> Result<Vec<u8>, LocationError> {
    capture_wsl_connected(args, WSL_TIMEOUT).and_then(wsl_stdout_or_error)
}

#[cfg(windows)]
pub(crate) fn capture_wsl_output(args: &[String]) -> Result<WslOutput, LocationError> {
    capture_wsl_connected(args, WSL_TIMEOUT)
}

/// WSL につながるまで待ち、`timeout` はつながってから数える。
/// コマンドが始まる前に落とされたときは 1 回だけ起動し直す。
#[cfg(windows)]
fn capture_wsl_connected(args: &[String], timeout: Duration) -> Result<WslOutput, LocationError> {
    let Some(args) = wsl_connected_args(args) else {
        return run_wsl(args, None, timeout).map(|(output, _)| output);
    };
    let started = Instant::now();
    let (output, connected) = run_wsl(&args, Some(WSL_CONNECT_TIMEOUT), timeout)?;
    let elapsed = started.elapsed();
    if connected || !wsl_connection_lost(elapsed) {
        return Ok(output);
    }
    crate::dlog::kv("wsl.connect.retry", &[
        ("elapsed_ms", &elapsed.as_millis().to_string()), ("message", &wsl_error_message(&output)),
    ]);
    let (output, connected) = run_wsl(&args, Some(wsl_connect_budget(elapsed)), timeout)?;
    if connected { Ok(output) } else { Err(LocationError::Timeout) }
}

#[cfg(windows)]
pub(crate) fn capture_wsl_with_timeout(args: &[String], timeout: Duration) -> Result<Vec<u8>, LocationError> {
    run_wsl(args, None, timeout).and_then(|(output, _)| wsl_stdout_or_error(output))
}

pub(super) fn wsl_service_timed_out(message: &str) -> bool {
    message.contains("Wsl/Service/WSAETIMEDOUT") || message.contains("Wsl/Service/0x8007274c")
}

/// Check the distro after a failed connection without running another launch or resume.
pub fn wsl_responding(distro: &str) -> Result<bool, LocationError> {
    validate_distro(distro)?;
    #[cfg(windows)]
    {
        let args = ["-d".into(), distro.into(), "--cd".into(), "/".into(), "--exec".into(), "/bin/true".into()];
        match capture_wsl_with_timeout(&args, Duration::from_secs(4)) {
            Ok(_) => Ok(true),
            Err(LocationError::Timeout) => Ok(false),
            Err(LocationError::Spawn(message)) if wsl_service_timed_out(&message) => Ok(false),
            Err(error) => Err(error),
        }
    }
    #[cfg(not(windows))]
    Err(LocationError::Unsupported)
}

/// `connect` があれば合図が届くまでその長さを待ち、`timeout` は合図から数える。
/// 戻り値の `bool` は合図が届いたか。
#[cfg(windows)]
fn run_wsl(args: &[String], connect: Option<Duration>, timeout: Duration) -> Result<(WslOutput, bool), LocationError> {
    use std::thread;

    let spec = LaunchSpec {
        program: "wsl.exe".to_string(),
        args: args.to_vec(),
        cwd: None,
        env: Vec::new(),
    };
    let mut child = super::windows_job::spawn(&spec, &[])
        .map_err(|err| LocationError::Spawn(err.to_string()))?;
    drop(child.stdin.take());
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let connected = Arc::new(OnceLock::new());
    let signal = Arc::clone(&connected);
    let out_thread = thread::spawn(move || match stdout {
        Some(stdout) if connect.is_some() => read_after_connected(stdout, || { let _ = signal.set(Instant::now()); }),
        stdout => read_pipe(stdout),
    });
    let err_thread = thread::spawn(move || read_pipe(stderr));
    if let Err(err) = child.start() {
        child.kill_tree();
        let deadline = Instant::now() + Duration::from_millis(200);
        join_bounded(out_thread, deadline);
        join_bounded(err_thread, deadline);
        return Err(LocationError::Spawn(err.to_string()));
    }
    let started = Instant::now();
    let expired = || match (connect, connected.get()) {
        (Some(connect), None) => started.elapsed() >= connect,
        (_, connected) => connected.unwrap_or(&started).elapsed() >= timeout,
    };
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if expired() => {
                child.kill_tree();
                let deadline = Instant::now() + Duration::from_millis(200);
                join_bounded(out_thread, deadline);
                join_bounded(err_thread, deadline);
                return Err(LocationError::Timeout);
            }
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(err) => {
                child.kill_tree();
                let deadline = Instant::now() + Duration::from_millis(200);
                join_bounded(out_thread, deadline);
                join_bounded(err_thread, deadline);
                return Err(LocationError::Spawn(err.to_string()));
            }
        }
    };
    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    Ok((WslOutput {
        code: status.code(),
        stdout,
        stderr,
    }, connected.get().is_some()))
}

#[cfg(windows)]
fn join_bounded<T>(handle: std::thread::JoinHandle<T>, deadline: Instant) {
    while !handle.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    if handle.is_finished() {
        let _ = handle.join();
    }
}

#[cfg(not(windows))]
pub(crate) fn capture_wsl(_args: &[String]) -> Result<Vec<u8>, LocationError> {
    Err(LocationError::Unsupported)
}

#[cfg(windows)]
fn read_pipe<R: std::io::Read>(mut pipe: Option<R>) -> Vec<u8> {
    let mut buf = Vec::new();
    if let Some(pipe) = pipe.as_mut() {
        let _ = pipe.read_to_end(&mut buf);
    }
    buf
}

/// スレッドの作業ディレクトリをホスト側に置くか、ロケーション側に置くか。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataPlacement {
    Host,
    Location,
}

/// `worktrees_root` と `scratch_root` は子が見る形式。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseDirs {
    pub worktrees_root: String,
    pub scratch_root: String,
    pub as_seen_by_host: PathBuf,
    pub as_seen_by_location: String,
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn join_location(base: &str, parts: &[&str]) -> String {
    let sep = if base.contains('\\') { '\\' } else { '/' };
    let trimmed = base.trim_end_matches(['/', '\\']);
    let mut out = if trimmed.is_empty() {
        sep.to_string()
    } else {
        trimmed.to_string()
    };
    for part in parts {
        if !out.ends_with(sep) {
            out.push(sep);
        }
        out.push_str(part);
    }
    out
}

fn base_pair(
    location: &Location,
    host_home: &Path,
    wsl_home: Option<&str>,
    placement: DataPlacement,
) -> Result<(String, String), LocationError> {
    match location {
        Location::Native => {
            let base = join_location(&path_text(host_home), &[".hisyocode"]);
            Ok((base.clone(), base))
        }
        Location::Wsl { distro } => {
            validate_distro(distro)?;
            match placement {
                DataPlacement::Location => {
                    let home = wsl_home.filter(|home| !home.is_empty()).ok_or(PathError::Empty)?;
                    let linux = linux_cwd(home)?;
                    let base = join_location(&linux, &[".hisyocode"]);
                    let host = to_windows_view(&base, distro, &WslPathCfg::default())?;
                    Ok((host, base))
                }
                DataPlacement::Host => {
                    let host = join_location(&path_text(host_home), &[".hisyocode"]);
                    let linux = to_location_path(
                        &host,
                        &Location::Wsl { distro: distro.clone() },
                        HostOs::Windows,
                        &WslPathCfg::default(),
                    )?;
                    Ok((host, linux))
                }
            }
        }
    }
}

/// `<base>/.hisyocode` の作業ディレクトリ。Native はホストのホーム。
/// WSL の `Location` は Linux ホームと、ホストが見る UNC。
/// WSL の `Host` はホストの `~/.hisyocode` と、WSL から見る `/mnt/<drive>/...`。
pub fn hisyocode_base(
    location: &Location,
    host_home: &Path,
    wsl_home: Option<&str>,
    placement: DataPlacement,
) -> Result<BaseDirs, LocationError> {
    let (host, linux) = base_pair(location, host_home, wsl_home, placement)?;
    Ok(BaseDirs {
        worktrees_root: join_location(&linux, &["worktrees"]),
        scratch_root: join_location(&linux, &["scratch"]),
        as_seen_by_host: PathBuf::from(&host),
        as_seen_by_location: linux,
    })
}

fn sanitize_component(name: &str) -> Result<&str, PathError> {
    if name.is_empty() {
        return Err(PathError::Empty);
    }
    if name.contains('\0') {
        return Err(PathError::Nul);
    }
    if name == "." || name == ".." || name.contains('/') || name.contains('\\') {
        return Err(PathError::EscapesRoot);
    }
    Ok(name)
}

/// `worktrees/<repo>/<branch>`。要素に空、`.`、`..`、区切りは入れない。
pub fn worktree_dir(base: &str, repo: &str, branch: &str) -> Result<String, PathError> {
    let repo = sanitize_component(repo)?;
    let branch = sanitize_component(branch)?;
    Ok(join_location(base, &["worktrees", repo, branch]))
}

/// `scratch/<id>`。要素の規則は `worktree_dir` と同じ。
pub fn scratch_dir(base: &str, id: &str) -> Result<String, PathError> {
    let id = sanitize_component(id)?;
    Ok(join_location(base, &["scratch", id]))
}

#[cfg(test)]
mod tests;
