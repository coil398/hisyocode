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
//! 各ディストロで `wsl.exe -d <distro> -- sh -lc 'command -v <program>'` を実行する。
//! セッションログの UNC は `\\wsl.localhost\<distro>\home\<user>\...`。

use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::collections::HashMap;
#[cfg(windows)]
use std::sync::{Arc, Mutex, OnceLock};
#[cfg(any(windows, test))]
use std::time::{Duration, Instant};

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
pub(super) fn wsl_agent_launch(spec: &LaunchSpec, watcher: &str) -> Result<LaunchSpec, LocationError> {
    const ISOLATE: &str = r#"exec setsid --wait bash -p -c "$1" hisyocode-agent "$PPID" linux "${@:2}""#;
    let mut launch = spec.clone();
    let Some(index) = launch.args.iter().position(|arg| arg == LOGIN_EXEC) else {
        return Err(LocationError::InvalidProgram);
    };
    launch.args.splice(index + 1..index + 1, [
        "bash".into(), "-c".into(), ISOLATE.into(), "hisyocode-agent".into(), bash_script(watcher),
    ]);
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
    let launch = wsl_agent_launch(&spec, "monitor script").unwrap();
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
        let launch = wsl_agent_launch(&spec, watcher).unwrap();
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
    let args = if let Some(path) = login_path {
        vec![
            "-d".to_string(),
            distro.to_string(),
            "--exec".to_string(),
            "env".to_string(),
            format!("PATH={path}"),
            "/bin/sh".to_string(),
            "-c".to_string(),
            format!("command -v {program}"),
        ]
    } else {
        vec![
            "-d".to_string(),
            distro.to_string(),
            "--exec".to_string(),
            "sh".to_string(),
            "-lc".to_string(),
            format!("command -v {program}"),
        ]
    };
    Ok(LaunchSpec {
        program: "wsl.exe".to_string(),
        args,
        cwd: None,
        env: Vec::new(),
    })
}

/// 起動するエージェントに足す環境変数。端末と同じ PATH と、呼び出し元のキー。
pub(crate) fn agent_env(location: &Location) -> Vec<(String, String)> {
    let path = match location {
        Location::Wsl { distro } => wsl_login_path(distro),
        Location::Native => crate::sys::agent_path(),
    };
    let caller = crate::mcp_selection::mcp_caller();
    path.map(|path| ("PATH".to_owned(), path)).into_iter()
        .chain(caller.map(|key| (crate::mcp_selection::CALLER_ENV.to_owned(), key)))
        .collect()
}

/// Windows ではログイン PATH と探索済みの補完パスを返す。
pub fn wsl_login_path(distro: &str) -> Option<String> {
    #[cfg(windows)]
    {
        let paths = WslPaths::for_distro(distro).ok()?;
        collect_wsl_login_path(
            paths.non_interactive(distro).ok(),
            |failure_ttl| paths.interactive(distro, failure_ttl).ok(),
            |probe_terminal, failure_ttl| {
                if probe_terminal {
                    paths.terminal(distro, failure_ttl).ok()
                } else {
                    paths.terminal.success()
                }
            },
        )
    }
    #[cfg(not(windows))]
    {
        let _ = distro;
        None
    }
}

#[cfg(any(windows, test))]
fn collect_wsl_login_path(
    primary: Option<String>,
    interactive: impl FnOnce(Option<Duration>) -> Option<String>,
    terminal: impl FnOnce(bool, Option<Duration>) -> Option<String>,
) -> Option<String> {
    let failure_ttl = primary.is_none().then_some(WSL_PATH_RETRY_AFTER);
    let interactive = interactive(failure_ttl);
    let terminal = terminal(interactive.is_none(), failure_ttl);
    let mut paths = [interactive, terminal, primary].into_iter().flatten();
    let mut path = paths.next()?;
    for extra in paths {
        for dir in extra.split(':').filter(|dir| !dir.is_empty()) {
            if !path.split(':').any(|entry| entry == dir) {
                path.push(':');
                path.push_str(dir);
            }
        }
    }
    Some(path)
}

#[cfg(windows)]
#[derive(Default)]
struct WslPaths {
    home: WslProbe<String>,
    non_interactive: WslProbe<String>,
    interactive: WslProbe<String>,
    terminal: WslProbe<String>,
    programs: Mutex<HashMap<String, Arc<WslProbe<Option<String>>>>>,
}

#[cfg(any(windows, test))]
struct WslProbe<T>(std::sync::Mutex<Option<(Instant, Result<T, LocationError>)>>);

#[cfg(any(windows, test))]
const WSL_PATH_RETRY_AFTER: Duration = Duration::from_secs(60);

#[cfg(any(windows, test))]
impl<T> Default for WslProbe<T> {
    fn default() -> Self {
        Self(std::sync::Mutex::new(None))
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
        let mut cached = self.0.lock().unwrap_or_else(|err| err.into_inner());
        if let Some((at, result)) = cached.as_ref() {
            let ttl = if result.is_ok() { success_ttl } else { failure_ttl };
            if ttl.is_none_or(|ttl| at.elapsed() < ttl) {
                return result.clone();
            }
        }
        let result = probe();
        *cached = (result.is_ok() || failure_ttl != Some(Duration::ZERO))
            .then(|| (Instant::now(), result.clone()));
        result
    }

    #[cfg(windows)]
    fn success(&self) -> Option<T> {
        let cached = self.0.lock().unwrap_or_else(|err| err.into_inner());
        cached.as_ref()?.1.as_ref().ok().cloned()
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

    fn non_interactive(&self, distro: &str) -> Result<String, LocationError> {
        self.non_interactive.get(None, Some(WSL_PATH_RETRY_AFTER), || Self::probe(distro, "non_interactive"))
    }

    fn interactive(&self, distro: &str, failure_ttl: Option<Duration>) -> Result<String, LocationError> {
        self.interactive.get(None, failure_ttl, || Self::probe(distro, "interactive"))
    }

    fn terminal(&self, distro: &str, failure_ttl: Option<Duration>) -> Result<String, LocationError> {
        self.terminal.get(None, failure_ttl, || Self::probe(distro, "tty"))
    }

    fn probe(distro: &str, mode: &str) -> Result<String, LocationError> {
        let started = std::time::Instant::now();
        let result = capture_wsl_with_timeout(&[
            "-d".into(), distro.into(), "--cd".into(), "~".into(),
            "--exec".into(), "/bin/sh".into(), "-c".into(), LOGIN_PATH_SCRIPT.into(),
            "hisyocode".into(), mode.into(),
        ], std::time::Duration::from_secs(15))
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
        let probe = paths.programs.lock().unwrap_or_else(|err| err.into_inner())
            .entry(program.to_owned()).or_default().clone();
        let check = |path: &str| {
            let mut spec = which_launch(distro, program, Some(path))?;
            if let Some(script) = spec.args.last_mut() {
                script.push_str(r#"; status=$?; case "$status" in 1|127) exit 0;; *) exit "$status";; esac"#);
            }
            Ok::<_, LocationError>(parse_command_v(&capture_wsl(&spec.args)?))
        };
        probe.get(Some(Duration::from_secs(60)), Some(WSL_PATH_RETRY_AFTER), || {
            resolve_wsl_program(
                || paths.non_interactive(distro),
                || paths.interactive(distro, Some(WSL_PATH_RETRY_AFTER)),
                || paths.terminal(distro, Some(WSL_PATH_RETRY_AFTER)),
                check,
            )
        })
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
    terminal: impl FnOnce() -> Result<String, LocationError>,
    check: impl Fn(&str) -> Result<Option<String>, LocationError>,
) -> Result<Option<String>, LocationError> {
    let primary = non_interactive().ok();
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
    match terminal() {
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

/// Windows では `wsl.exe -l -q` のあと、各ディストロで `command -v` する。
/// それ以外のホストは `None`。失敗したディストロは飛ばす。
pub fn find_program_in_wsl(program: &str) -> Option<WslProgram> {
    if validate_program(program).is_err() {
        return None;
    }
    #[cfg(windows)]
    {
        let query = quiet_distro_query();
        let bytes = capture_wsl(&query.args).ok()?;
        std::thread::scope(|scope| {
            let probes: Vec<_> = parse_quiet_distros(&bytes).into_iter()
                .filter(|name| is_user_distro(name))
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
        let bytes = capture_wsl(&["-l".to_string(), "-v".to_string()])?;
        return Ok(parse_distro_list(&bytes));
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
        return WslPaths::for_distro(distro)?.home.get(Some(Duration::from_secs(300)), Some(Duration::ZERO), || {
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
        });
    }
    #[cfg(not(windows))]
    Err(LocationError::Unsupported)
}

#[cfg(windows)]
pub(crate) fn remember_wsl_home(distro: &str, home: String) {
    if let Ok(paths) = WslPaths::for_distro(distro) {
        let mut cached = paths.home.0.lock().unwrap_or_else(|err| err.into_inner());
        *cached = Some((Instant::now(), Ok(home)));
    }
}

#[cfg(windows)]
pub(crate) fn capture_wsl(args: &[String]) -> Result<Vec<u8>, LocationError> {
    capture_wsl_with_timeout(args, WSL_TIMEOUT)
}

#[cfg(windows)]
pub(crate) fn capture_wsl_with_timeout(args: &[String], timeout: std::time::Duration) -> Result<Vec<u8>, LocationError> {
    use std::process::Stdio;
    use std::thread;
    use std::time::{Duration, Instant};

    let mut command = crate::sys::cmd("wsl.exe");
    command.args(args);
    command.stdin(Stdio::null());
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|err| LocationError::Spawn(err.to_string()))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_thread = thread::spawn(move || read_pipe(stdout));
    let err_thread = thread::spawn(move || read_pipe(stderr));
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() >= timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(LocationError::Timeout);
            }
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(err) => return Err(LocationError::Spawn(err.to_string())),
        }
    };
    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    if !status.success() {
        let message = decode_wsl_text(&stderr);
        let message = message.trim();
        let message = if message.is_empty() {
            format!("exit {status}")
        } else if message.chars().count() > 400 {
            let end = message.char_indices().nth(400).map(|(idx, _)| idx).unwrap_or(message.len());
            message[..end].to_string()
        } else {
            message.to_string()
        };
        return Err(LocationError::Spawn(message));
    }
    Ok(stdout)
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
mod tests {
    use super::*;
    use crate::agent::StartParams;
    use crate::session::PermissionMode;
    use std::ffi::OsStr;

    fn wsl(distro: &str) -> Location {
        Location::Wsl { distro: distro.to_string() }
    }

    fn cfg() -> WslPathCfg {
        WslPathCfg::default()
    }

    fn windir() -> WslPathCfg {
        WslPathCfg {
            mount_root: "/windir/".to_string(),
        }
    }

    fn to_wsl(input: &str) -> Result<String, PathError> {
        to_location_path(input, &wsl("Ubuntu"), HostOs::Windows, &cfg())
    }

    fn to_win(input: &str) -> Result<String, PathError> {
        to_location_path(input, &Location::Native, HostOs::Windows, &cfg())
    }

    #[test]
    fn windows_and_unc_become_linux_paths() {
        assert_eq!(to_wsl(r"C:\Users\a\x").unwrap(), "/mnt/c/Users/a/x");
        assert_eq!(to_wsl("C:/Users/a/x").unwrap(), "/mnt/c/Users/a/x");
        assert_eq!(to_wsl(r"c:\Users\a\x").unwrap(), "/mnt/c/Users/a/x");
        assert_eq!(to_wsl(r"C:\").unwrap(), "/mnt/c");
        assert_eq!(to_wsl("C:/").unwrap(), "/mnt/c");
        assert_eq!(to_wsl(r"C:\Users\a\x\").unwrap(), "/mnt/c/Users/a/x");
        assert_eq!(to_wsl(r"C:\Users\.\a\b\..\c").unwrap(), "/mnt/c/Users/a/c");
        assert_eq!(to_wsl(r"C:\Users\あ\x").unwrap(), "/mnt/c/Users/あ/x");
        assert_eq!(to_wsl(r"\\wsl$\Ubuntu\home\a").unwrap(), "/home/a");
        assert_eq!(to_wsl(r"\\wsl.localhost\Ubuntu\home\a").unwrap(), "/home/a");
        assert_eq!(to_wsl(r"\\WSL$\ubuntu\home\a").unwrap(), "/home/a");
        assert_eq!(to_wsl("//wsl$/Ubuntu/home/a/").unwrap(), "/home/a");
        assert_eq!(to_wsl(r"\\wsl.localhost\Ubuntu").unwrap(), "/");
        assert_eq!(to_wsl("/home/a/").unwrap(), "/home/a");
        assert_eq!(to_wsl("/mnt/c/x").unwrap(), "/mnt/c/x");
        assert_eq!(to_wsl(r"\\wsl$\Other\home\a"), Err(PathError::OtherDistro));
        assert_eq!(to_wsl(r"\\wsl$\Ubuntu-22.04\home\a"), Err(PathError::OtherDistro));
    }

    #[test]
    fn linux_paths_become_windows_paths() {
        assert_eq!(to_win("/mnt/c/x").unwrap(), r"C:\x");
        assert_eq!(to_win("/mnt/c/Users/a/x").unwrap(), r"C:\Users\a\x");
        assert_eq!(to_win("/mnt/c").unwrap(), r"C:\");
        assert_eq!(to_win("/mnt/c/").unwrap(), r"C:\");
        assert_eq!(to_win("/mnt/C/Users/あ/x/").unwrap(), r"C:\Users\あ\x");
        assert_eq!(to_win(r"C:/Users/a/x").unwrap(), r"C:\Users\a\x");
        assert_eq!(to_win(r"\\wsl$\Ubuntu\home\a").unwrap(), r"\\wsl.localhost\Ubuntu\home\a");
        assert_eq!(to_windows_view("/home/a", "Ubuntu", &cfg()).unwrap(), r"\\wsl.localhost\Ubuntu\home\a");
        assert_eq!(to_windows_view("/mnt/c/x", "Ubuntu", &cfg()).unwrap(), r"C:\x");
        assert_eq!(to_windows_view("/mnt/c", "Ubuntu", &cfg()).unwrap(), r"C:\");
        assert_eq!(to_win("/home/a"), Err(PathError::NotNative));
    }

    #[test]
    fn mount_root_override_round_trips() {
        let cfg = windir();
        assert_eq!(
            to_location_path(r"C:\Users\a\x", &wsl("Ubuntu"), HostOs::Windows, &cfg).unwrap(),
            "/windir/c/Users/a/x"
        );
        assert_eq!(
            to_location_path("/windir/c/Users/a/x", &Location::Native, HostOs::Windows, &cfg).unwrap(),
            r"C:\Users\a\x"
        );
        assert_eq!(
            to_location_path(r"D:\", &wsl("Ubuntu"), HostOs::Windows, &cfg).unwrap(),
            "/windir/d"
        );
        let root = WslPathCfg {
            mount_root: "/".to_string(),
        };
        assert_eq!(
            to_location_path(r"C:\x", &wsl("Ubuntu"), HostOs::Windows, &root).unwrap(),
            "/c/x"
        );
    }

    #[test]
    fn path_rejects_relative_nul_foreign_unc_and_escape() {
        assert_eq!(to_wsl(""), Err(PathError::Empty));
        assert_eq!(to_wsl("Users\\a"), Err(PathError::Relative));
        assert_eq!(to_wsl(".."), Err(PathError::Relative));
        assert_eq!(to_wsl("C:foo"), Err(PathError::Relative));
        assert_eq!(to_wsl("C:"), Err(PathError::Relative));
        assert_eq!(to_wsl("/home/a\0/b"), Err(PathError::Nul));
        assert_eq!(to_wsl(r"\\server\share\a"), Err(PathError::NotWslUnc));
        assert_eq!(to_wsl(r"\\?\C:\Users"), Err(PathError::NotWslUnc));
        assert_eq!(to_wsl("/foo/../../etc"), Err(PathError::EscapesRoot));
        assert_eq!(to_wsl(r"C:\..\Windows"), Err(PathError::EscapesRoot));
        assert_eq!(to_wsl(r"\\wsl$\Ubuntu\..\etc"), Err(PathError::EscapesRoot));
        assert_eq!(to_wsl("/foo/../bar").unwrap(), "/bar");
        assert_eq!(
            to_location_path(r"C:\Users\a", &Location::Native, HostOs::Unix, &cfg()),
            Err(PathError::NotNative)
        );
    }

    fn bad_mount() -> WslPathCfg {
        WslPathCfg {
            mount_root: "mnt".to_string(),
        }
    }

    #[test]
    fn bad_mount_root_is_rejected() {
        let cfg = bad_mount();
        assert_eq!(
            to_location_path(r"C:\x", &wsl("Ubuntu"), HostOs::Windows, &cfg),
            Err(PathError::BadMount)
        );
    }

    fn spec(cwd: Option<&str>, env: Vec<(&str, &str)>, program: &str, args: &[&str]) -> CommandSpec {
        CommandSpec {
            program: program.to_string(),
            args: args.iter().map(|arg| (*arg).to_string()).collect(),
            cwd: cwd.map(str::to_string),
            env: env.into_iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        }
    }

    #[test]
    fn user_values_stay_separate_argv_elements() {
        let launch = build_launch(
            &wsl("Ubuntu"),
            &spec(
                Some("/mnt/c/Users/me/My Documents"),
                vec![("FOO", "bar baz\"$();")],
                "my codex",
                &["app server", "quote'\"end", "$(rm -rf /)", "a;b", "line\nbreak"],
            ),
            HostOs::Windows,
        )
        .unwrap();
        assert_eq!(
            launch.args,
            vec![
                "-d".to_string(),
                "Ubuntu".to_string(),
                "--cd".to_string(),
                "/mnt/c/Users/me/My Documents".to_string(),
                "--exec".to_string(),
                "bash".to_string(),
                "-lc".to_string(),
                LOGIN_EXEC.to_string(),
                "env".to_string(),
                "FOO=bar baz\"$();".to_string(),
                "my codex".to_string(),
                "app server".to_string(),
                "quote'\"end".to_string(),
                "$(rm -rf /)".to_string(),
                "a;b".to_string(),
                "line\nbreak".to_string(),
            ]
        );
        assert_eq!(launch.args[7], r#"exec "$0" "$@""#);
        assert!(!launch.args[7].contains("line\nbreak"));
        assert!(!launch.args[7].contains("$(rm"));
        assert_eq!(launch.program, "wsl.exe");
        assert_eq!(launch.cwd, None);
    }

    #[test]
    fn codex_app_server_in_ubuntu_uses_linux_cwd() {
        let cwd = to_wsl(r"C:\Users\me\proj").unwrap();
        assert_eq!(cwd, "/mnt/c/Users/me/proj");
        let launch = build_launch(
            &wsl("Ubuntu"),
            &spec(Some(&cwd), vec![("CODEX_HOME", "/home/me/.codex")], "codex", &["app-server"]),
            HostOs::Windows,
        )
        .unwrap();
        assert_eq!(launch.program, "wsl.exe");
        assert_eq!(
            launch.args,
            vec![
                "-d".to_string(),
                "Ubuntu".to_string(),
                "--cd".to_string(),
                "/mnt/c/Users/me/proj".to_string(),
                "--exec".to_string(),
                "bash".to_string(),
                "-lc".to_string(),
                r#"exec "$0" "$@""#.to_string(),
                "env".to_string(),
                "CODEX_HOME=/home/me/.codex".to_string(),
                "codex".to_string(),
                "app-server".to_string(),
            ]
        );
        assert_eq!(launch.cwd, None);
        assert_eq!(launch.env, vec![("CODEX_HOME".to_string(), "/home/me/.codex".to_string())]);
        let mut command = crate::sys::cmd(&launch.program);
        apply_to_command(&launch, &mut command);
        assert_eq!(command.get_program(), OsStr::new("wsl.exe"));
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(args.len(), launch.args.len());
        assert_eq!(args[0], OsStr::new("-d"));
        assert_eq!(args[10], OsStr::new("codex"));
        assert_eq!(args[11], OsStr::new("app-server"));
        assert!(command.get_current_dir().is_none());
        assert!(command
            .get_envs()
            .any(|(key, value)| key == OsStr::new("CODEX_HOME") && value == Some(OsStr::new("/home/me/.codex"))));
    }

    #[test]
    fn native_launch_passes_cwd_through() {
        let launch = build_launch(
            &Location::Native,
            &spec(Some("/tmp/proj"), vec![("A", "B")], "codex", &["app-server"]),
            HostOs::Unix,
        )
        .unwrap();
        assert_eq!(launch.program, "codex");
        assert_eq!(launch.args, vec!["app-server".to_string()]);
        assert_eq!(launch.cwd, Some(PathBuf::from("/tmp/proj")));
        assert_eq!(launch.env, vec![("A".to_string(), "B".to_string())]);
    }

    #[test]
    fn wsl_on_unix_host_is_rejected() {
        let err = build_launch(&wsl("Ubuntu"), &spec(None, vec![], "codex", &[]), HostOs::Unix).unwrap_err();
        assert_eq!(err, LocationError::WslNeedsWindowsHost);
    }

    #[test]
    fn distro_names_and_env_keys_are_checked() {
        let cases = [
            ("Ubuntu", true),
            ("Ubuntu-22.04", true),
            ("docker-desktop", true),
            ("", false),
            ("-d", false),
            ("--exec", false),
            ("my distro", false),
            ("a\nb", false),
            ("a\0b", false),
            ("tab\there", false),
        ];
        for (name, ok) in cases {
            let result = build_launch(&wsl(name), &spec(None, vec![], "codex", &[]), HostOs::Windows);
            assert_eq!(result.is_ok(), ok, "{name:?}");
        }
        let bad_env = build_launch(
            &wsl("Ubuntu"),
            &spec(None, vec![("A-B", "1")], "codex", &[]),
            HostOs::Windows,
        );
        assert_eq!(bad_env, Err(LocationError::InvalidEnvKey));
        let good = build_launch(
            &wsl("Ubuntu"),
            &spec(None, vec![("_OK1", "")], "codex", &[]),
            HostOs::Windows,
        )
        .unwrap();
        assert!(good.args.iter().any(|arg| arg == "_OK1="));
    }

    #[test]
    fn wsl_launch_converts_drive_and_unc_cwd() {
        let drive = build_launch(
            &wsl("Ubuntu"),
            &spec(Some(r"C:\Users\me"), vec![], "codex", &[]),
            HostOs::Windows,
        )
        .unwrap();
        assert!(drive.args.windows(2).any(|pair| pair == ["--cd", "/mnt/c/Users/me"]));
        assert!(drive.cwd.is_none());
        assert!(drive.args.iter().all(|arg| !arg.contains('\\') && !arg.contains(":/")));
        let unc = build_launch(
            &wsl("Ubuntu"),
            &spec(Some(r"\\wsl.localhost\Ubuntu\home\me\proj"), vec![], "grok", &["agent", "--no-leader", "stdio"]),
            HostOs::Windows,
        )
        .unwrap();
        assert!(unc.args.windows(2).any(|pair| pair == ["--cd", "/home/me/proj"]));
        let dollar = build_launch(
            &wsl("Ubuntu"),
            &spec(Some(r"\\wsl$\Ubuntu\home\me\proj"), vec![], "agy", &["acp"]),
            HostOs::Windows,
        )
        .unwrap();
        assert!(dollar.args.windows(2).any(|pair| pair == ["--cd", "/home/me/proj"]));
        assert_eq!(
            build_launch(
                &wsl("Ubuntu"),
                &spec(Some(r"\\wsl$\Debian\home\me"), vec![], "codex", &[]),
                HostOs::Windows,
            )
            .unwrap_err(),
            LocationError::Path(PathError::OtherDistro)
        );
        assert_eq!(windows_view("/mnt/c/Users/me", "Ubuntu").unwrap(), r"C:\Users\me");
        assert_eq!(
            windows_view("/home/me/.codex", "Ubuntu").unwrap(),
            r"\\wsl.localhost\Ubuntu\home\me\.codex"
        );
        assert_eq!(
            location_cwd(r"C:\Users\me", &wsl("Ubuntu"), HostOs::Windows).unwrap(),
            "/mnt/c/Users/me"
        );
        assert_eq!(
            location_cwd(r"C:\Users\me", &Location::Native, HostOs::Windows).unwrap(),
            r"C:\Users\me"
        );
    }

    fn utf16(text: &str, bom: bool) -> Vec<u8> {
        let mut out = Vec::new();
        if bom {
            out.extend_from_slice(&[0xFF, 0xFE]);
        }
        for unit in text.encode_utf16() {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        out
    }

    const LIST: &str = "\
  NAME                   STATE           VERSION\r\n\
* Ubuntu                 Running         2\r\n\
  Debian                 Stopped         1\r\n\
  docker-desktop         Stopped         2\r\n\
  docker-desktop-data    Stopped         2\r\n\
  Arch                   Installing      2\r\n\
  Weird                  Exporting       x\r\n";

    fn assert_list(distros: &[Distro]) {
        assert_eq!(distros.len(), 6);
        assert_eq!(distros[0].name, "Ubuntu");
        assert!(distros[0].is_default);
        assert_eq!(distros[0].state, DistroState::Running);
        assert_eq!(distros[0].wsl_version, Some(2));
        assert!(!distros[0].internal);
        assert_eq!(distros[1].name, "Debian");
        assert!(!distros[1].is_default);
        assert_eq!(distros[1].state, DistroState::Stopped);
        assert_eq!(distros[1].wsl_version, Some(1));
        assert!(distros[2].internal && distros[2].name == "docker-desktop");
        assert!(distros[3].internal && distros[3].name == "docker-desktop-data");
        assert_eq!(distros[4].state, DistroState::Other("Installing".to_string()));
        assert_eq!(distros[4].wsl_version, Some(2));
        assert_eq!(distros[5].state, DistroState::Other("Exporting".to_string()));
        assert_eq!(distros[5].wsl_version, None);
        assert!(distros.iter().all(|distro| distro.name != "NAME"));
    }

    #[test]
    fn parse_verbose_list_utf16_and_utf8() {
        assert_list(&parse_distro_list(&utf16(LIST, true)));
        assert_list(&parse_distro_list(&utf16(LIST, false)));
        assert_list(&parse_distro_list(LIST.as_bytes()));
        let lf = LIST.replace("\r\n", "\n");
        assert_list(&parse_distro_list(&utf16(&lf, true)));
    }

    #[test]
    fn parse_skips_localized_header() {
        let text = "\
  名前                   状態            バージョン\r\n\
* Ubuntu                 Running         2\r\n\
  Debian                 Stopped         1\r\n";
        let distros = parse_distro_list(&utf16(&text, true));
        assert_eq!(distros.len(), 2);
        assert_eq!(distros[0].name, "Ubuntu");
        assert!(distros[0].is_default);
        assert_eq!(distros[1].name, "Debian");
        assert_eq!(distros[1].state, DistroState::Stopped);
        assert!(distros.iter().all(|distro| distro.name != "名前"));
    }

    #[test]
    fn unix_host_lists_no_distros() {
        assert_eq!(list_distros(HostOs::Unix).unwrap(), Vec::<Distro>::new());
    }

    #[test]
    fn list_location_choices_unix_is_native_only() {
        assert_eq!(
            list_location_choices(HostOs::Unix),
            vec![Location::Native]
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn windows_only_spawns_are_unsupported_on_unix() {
        assert_eq!(list_distros(HostOs::Windows), Err(LocationError::Unsupported));
        assert_eq!(wsl_home("Ubuntu"), Err(LocationError::Unsupported));
    }

    #[test]
    fn data_placement_native_wsl_location_and_wsl_host() {
        let native = hisyocode_base(&Location::Native, Path::new("/home/me"), None, DataPlacement::Host).unwrap();
        assert_eq!(native.as_seen_by_location, "/home/me/.hisyocode");
        assert_eq!(native.as_seen_by_host, PathBuf::from("/home/me/.hisyocode"));
        assert_eq!(native.worktrees_root, "/home/me/.hisyocode/worktrees");
        assert_eq!(native.scratch_root, "/home/me/.hisyocode/scratch");

        let on_linux = hisyocode_base(&wsl("Ubuntu"), Path::new(r"C:\Users\me"), Some("/home/me"), DataPlacement::Location).unwrap();
        assert_eq!(on_linux.as_seen_by_location, "/home/me/.hisyocode");
        assert_eq!(
            on_linux.as_seen_by_host,
            PathBuf::from(r"\\wsl.localhost\Ubuntu\home\me\.hisyocode")
        );
        assert_eq!(on_linux.worktrees_root, "/home/me/.hisyocode/worktrees");
        assert_eq!(on_linux.scratch_root, "/home/me/.hisyocode/scratch");

        let on_host = hisyocode_base(&wsl("Ubuntu"), Path::new(r"C:\Users\me"), None, DataPlacement::Host).unwrap();
        assert_eq!(on_host.as_seen_by_host, PathBuf::from(r"C:\Users\me\.hisyocode"));
        assert_eq!(on_host.as_seen_by_location, "/mnt/c/Users/me/.hisyocode");
        assert_eq!(on_host.worktrees_root, "/mnt/c/Users/me/.hisyocode/worktrees");
        assert_eq!(on_host.scratch_root, "/mnt/c/Users/me/.hisyocode/scratch");
    }

    #[test]
    fn worktree_and_scratch_dirs_reject_unsafe_components() {
        assert_eq!(
            worktree_dir("/home/me/.hisyocode", "repo", "feat").unwrap(),
            "/home/me/.hisyocode/worktrees/repo/feat"
        );
        assert_eq!(
            worktree_dir(r"\\wsl.localhost\Ubuntu\home\me\.hisyocode", "リポ", "br").unwrap(),
            r"\\wsl.localhost\Ubuntu\home\me\.hisyocode\worktrees\リポ\br"
        );
        assert_eq!(scratch_dir("/home/me/.hisyocode", "id1").unwrap(), "/home/me/.hisyocode/scratch/id1");
        assert_eq!(worktree_dir("/home/me/.hisyocode", "..", "feat"), Err(PathError::EscapesRoot));
        assert_eq!(worktree_dir("/home/me/.hisyocode", "a/b", "feat"), Err(PathError::EscapesRoot));
        assert_eq!(worktree_dir("/home/me/.hisyocode", "", "feat"), Err(PathError::Empty));
        assert_eq!(scratch_dir("/home/me/.hisyocode", r"a\b"), Err(PathError::EscapesRoot));
        assert_eq!(scratch_dir("/home/me/.hisyocode", "."), Err(PathError::EscapesRoot));
    }

    #[test]
    fn quiet_list_and_which_commands_are_fixed_argv() {
        let list = quiet_distro_query();
        assert_eq!(list.program, "wsl.exe");
        assert_eq!(list.args, vec!["-l".to_string(), "-q".to_string()]);
        assert!(list.cwd.is_none());

        let which = which_launch("Ubuntu", "codex", None).unwrap();
        assert_eq!(which.program, "wsl.exe");
        assert_eq!(
            which.args,
            vec![
                "-d".to_string(),
                "Ubuntu".to_string(),
                "--exec".to_string(),
                "sh".to_string(),
                "-lc".to_string(),
                "command -v codex".to_string(),
            ]
        );
        assert!(which.cwd.is_none());
        assert!(which.args.iter().all(|arg| !arg.contains(":\\") && !arg.contains("\\\\")));

        for program in ["claude", "codex", "grok", "opencode", "agy"] {
            let launch = which_launch("Debian", program, None).unwrap();
            assert_eq!(launch.args.last().map(String::as_str), Some(format!("command -v {program}")).as_deref());
        }
        assert_eq!(which_launch("Ubuntu", "codex;rm", None).unwrap_err(), LocationError::InvalidProgram);
        assert_eq!(which_launch("Ubuntu", "-codex", None).unwrap_err(), LocationError::InvalidProgram);
        assert_eq!(which_launch("Ubuntu", "../codex", None).unwrap_err(), LocationError::InvalidProgram);
        assert_eq!(which_launch("-d", "codex", None).unwrap_err(), LocationError::InvalidDistro);
    }

    #[test]
    fn which_uses_login_path_as_fixed_argv() {
        let launch = which_launch("Ubuntu", "opencode", Some("/home/me/.opencode/bin:/home/linuxbrew/.linuxbrew/bin:/usr/bin")).unwrap();
        assert_eq!(
            launch.args,
            vec![
                "-d",
                "Ubuntu",
                "--exec",
                "env",
                "PATH=/home/me/.opencode/bin:/home/linuxbrew/.linuxbrew/bin:/usr/bin",
                "/bin/sh",
                "-c",
                "command -v opencode",
            ]
        );
    }

    #[test]
    fn parse_login_path_finds_marker_and_rejects_missing_marker() {
        let bytes = b"\x1b[?2004hstartup notice\r\n__HISYOCODE_PATH__invalid\r\n\
            __HISYOCODE_PATH__/home/me/bin:/usr/bin\r\n\x1b[?2004lmore output\r\n";
        assert_eq!(parse_login_path(bytes).as_deref(), Some("/home/me/bin:/usr/bin"));
        assert_eq!(parse_login_path(b"startup output\n/usr/bin\n"), None);
        assert_eq!(parse_login_path(&utf16("__HISYOCODE_PATH__/home/me/bin:/usr/bin\r\n", true))
            .as_deref(), Some("/home/me/bin:/usr/bin"));
        assert_eq!(parse_command_v(b"startup warning\r\n/home/me/bin/codex\r\n").as_deref(),
            Some("/home/me/bin/codex"));
    }

    #[test]
    fn wsl_program_probes_only_the_paths_it_needs() {
        let found = Some("/bin/test-agent".to_owned());
        assert_eq!(
            resolve_wsl_program(
                || Ok("/bin".into()), || panic!("interactive probe"), || panic!("terminal probe"),
                |_| Ok(found.clone()),
            ),
            Ok(found.clone()),
        );
        assert_eq!(
            resolve_wsl_program(
                || Ok("/bin".into()), || Ok("/interactive/bin".into()), || panic!("terminal probe"),
                |path| Ok(if path == "/interactive/bin" { found.clone() } else { None }),
            ),
            Ok(found.clone()),
        );
        assert_eq!(
            resolve_wsl_program(
                || Ok("/bin".into()), || Err(LocationError::Timeout), || Ok("/tty/bin".into()),
                |path| Ok(if path == "/tty/bin" { found.clone() } else { None }),
            ),
            Ok(found),
        );
    }

    #[test]
    fn wsl_probe_shares_negative_lookups_and_retries_failures_after_cooldown() {
        let ttl = WSL_PATH_RETRY_AFTER;
        let probe = WslProbe::<Option<String>>::default();
        assert_eq!(probe.get(Some(ttl), Some(ttl), || Err(LocationError::Timeout)), Err(LocationError::Timeout));
        assert_eq!(probe.get(Some(ttl), Some(ttl), || panic!("repeated failure")), Err(LocationError::Timeout));
        probe.0.lock().unwrap().as_mut().unwrap().0 -= ttl;
        assert_eq!(probe.get(Some(ttl), Some(ttl), || Ok(None)), Ok(None));
        assert_eq!(probe.get(Some(ttl), Some(ttl), || panic!("repeated miss")), Ok(None));

        let home = WslProbe::<String>::default();
        assert_eq!(home.get(Some(ttl), Some(Duration::ZERO), || Err(LocationError::Timeout)), Err(LocationError::Timeout));
        assert_eq!(home.get(Some(ttl), Some(Duration::ZERO), || Ok("/home/test".into())), Ok("/home/test".into()));
    }

    #[test]
    fn wsl_launch_path_includes_interactive_path_after_five_minutes() {
        let interactive = WslProbe::default();
        let collect = |probe: fn() -> Result<String, LocationError>| collect_wsl_login_path(
            Some("/usr/bin:/bin".into()),
            |failure_ttl| interactive.get(None, failure_ttl, probe).ok(),
            |probe_terminal, _| {
                assert!(!probe_terminal);
                Some("/tty/bin:/usr/bin".into())
            },
        );
        let expected = Some("/nvm/bin:/usr/bin:/tty/bin:/bin");
        assert_eq!(collect(|| Ok("/nvm/bin:/usr/bin".into())).as_deref(), expected);
        interactive.0.lock().unwrap().as_mut().unwrap().0 -= Duration::from_secs(301);
        assert_eq!(collect(|| panic!("repeated interactive probe")).as_deref(), expected);
        assert_eq!(collect_wsl_login_path(Some("/usr/bin".into()), |_| None, |probe_terminal, _| {
            assert!(probe_terminal);
            Some("/tty/bin".into())
        }).as_deref(), Some("/tty/bin:/usr/bin"));
    }

    #[test]
    fn wsl_launch_path_prefers_interactive_node() {
        let path = collect_wsl_login_path(
            Some("/usr/bin:/bin".into()),
            |_| Some("/nvm/bin:/usr/bin".into()),
            |probe_terminal, _| {
                assert!(!probe_terminal);
                None
            },
        );
        assert_eq!(path.as_deref(), Some("/nvm/bin:/usr/bin:/bin"));
    }

    #[test]
    fn wsl_launch_path_retries_failed_shells_only_without_a_primary_path() {
        for primary in [Some("/usr/bin:/bin".to_owned()), None] {
            let interactive = WslProbe::default();
            let terminal = WslProbe::default();
            let collect = |probe: fn() -> Result<String, LocationError>| collect_wsl_login_path(
                primary.clone(),
                |failure_ttl| interactive.get(None, failure_ttl, probe).ok(),
                |probe_terminal, failure_ttl| {
                    assert!(probe_terminal);
                    terminal.get(None, failure_ttl, probe).ok()
                },
            );
            assert_eq!(collect(|| Err(LocationError::Timeout)), primary);
            for probe in [&interactive, &terminal] {
                probe.0.lock().unwrap().as_mut().unwrap().0 -= WSL_PATH_RETRY_AFTER;
            }
            if primary.is_some() {
                assert_eq!(collect(|| panic!("repeated failed shell probe")), primary);
            } else {
                let calls = std::cell::Cell::new(0);
                let path = collect_wsl_login_path(
                    None,
                    |failure_ttl| interactive.get(None, failure_ttl, || {
                        calls.set(calls.get() + 1);
                        Err(LocationError::Timeout)
                    }).ok(),
                    |probe_terminal, failure_ttl| {
                        assert!(probe_terminal);
                        terminal.get(None, failure_ttl, || Ok("/tty/bin".into())).ok()
                    },
                );
                assert_eq!(calls.get(), 1);
                assert_eq!(path.as_deref(), Some("/tty/bin"));
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn probe_finds_executable_added_by_interactive_shell() {
        use std::{fs, os::unix::fs::PermissionsExt};

        let temp = tempfile::tempdir().unwrap();
        let install = temp.path().join("interactive-bin");
        fs::create_dir(&install).unwrap();
        let executable = install.join("interactive-agent");
        let write_executable = |path: &Path, contents: &str| {
            fs::write(path, contents).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        };
        write_executable(&executable, "#!/bin/sh\nexit 0\n");
        let shell = temp.path().join("login-shell");
        write_executable(&shell, r#"#!/bin/sh
[ "$1" != "-lc" ] || exec /bin/sh -c "$2"
[ "$1" = "-lic" ] || exit 2
exec /bin/bash --noprofile --rcfile "$TEST_RC" -ic "$2"
"#);
        write_executable(&temp.path().join("getent"), r#"#!/bin/sh
printf 'test:x:1000:1000::/tmp:%s\n' "$TEST_SHELL"
"#);
        let rc = temp.path().join("bashrc");
        fs::write(&rc, "printf 'shell startup notice\\n'\nexport PATH=\"$TEST_BIN:$PATH\"\n").unwrap();
        let clean_path = format!("{}:/usr/bin:/bin", temp.path().display());
        let cargo_bin = temp.path().join(".cargo/bin");
        fs::create_dir_all(&cargo_bin).unwrap();
        let run_probe = |program, path: &str| {
            let spec = which_launch("Ubuntu", program, Some(path)).unwrap();
            crate::sys::cmd(&spec.args[3]).args(&spec.args[4..]).output().unwrap()
        };
        assert!(!run_probe("interactive-agent", &clean_path).status.success());
        let login_path = |mode| {
            let output = crate::sys::cmd("/bin/sh")
                .args(["-c", LOGIN_PATH_SCRIPT, "hisyocode", mode])
                .env("HOME", temp.path())
                .env("PATH", &clean_path)
                .env("TEST_SHELL", &shell)
                .env("TEST_RC", &rc)
                .env("TEST_BIN", &install)
                .output().unwrap();
            assert!(output.status.success(), "{:?}", output);
            parse_login_path(&output.stdout).unwrap()
        };
        let path = login_path("non_interactive");
        assert!(path.split(':').any(|dir| Some(dir) == cargo_bin.to_str()));
        assert!(!run_probe("interactive-agent", &path).status.success());
        let found = run_probe("interactive-agent", &login_path("interactive"));
        assert_eq!(parse_command_v(&found.stdout).as_deref(), executable.to_str());

        fs::write(&rc, "[ ! -t 0 ] || export PATH=\"$TEST_BIN:$PATH\"\n").unwrap();
        let interactive = login_path("interactive");
        assert!(!run_probe("interactive-agent", &interactive).status.success());
        let terminal = WslProbe::default();
        let tty_probes = std::cell::Cell::new(0);
        let resolve = |program| resolve_wsl_program(
            || Ok(path.clone()),
            || Ok(interactive.clone()),
            || terminal.get(None, Some(WSL_PATH_RETRY_AFTER), || {
                tty_probes.set(tty_probes.get() + 1);
                Ok(login_path("tty"))
            }),
            |path| Ok(parse_command_v(&run_probe(program, path).stdout)),
        ).unwrap();
        assert_eq!(resolve("missing-one"), None);
        assert_eq!(resolve("missing-two"), None);
        assert_eq!(resolve("interactive-agent").as_deref(), executable.to_str());
        assert_eq!(tty_probes.get(), 1);
    }

    #[test]
    fn parse_quiet_distros_reads_utf16le_and_utf8() {
        let text = "Ubuntu\r\nDebian\r\ndocker-desktop\r\n\r\nUbuntu-テスト\r\n";
        let parsed = parse_quiet_distros(&utf16(text, true));
        assert_eq!(parsed, vec!["Ubuntu", "Debian", "docker-desktop", "Ubuntu-テスト"]);
        assert_eq!(parse_quiet_distros(&utf16(text, false)), parsed);
        assert_eq!(parse_quiet_distros(text.as_bytes()), parsed);
        assert!(is_user_distro("Ubuntu"));
        assert!(is_user_distro("Ubuntu-テスト"));
        assert!(!is_user_distro("docker-desktop"));
        assert!(!is_user_distro("docker-desktop-data"));
        assert!(!is_user_distro("my distro"));
    }

    #[test]
    fn command_v_keeps_only_linux_absolute_paths() {
        assert_eq!(parse_command_v(b"/usr/bin/codex\n"), Some("/usr/bin/codex".to_string()));
        assert_eq!(
            parse_command_v("/home/me/.local/bin/codex\n".as_bytes()),
            Some("/home/me/.local/bin/codex".to_string())
        );
        assert_eq!(parse_command_v(b"codex\n"), None);
        assert_eq!(parse_command_v(b"C:\\codex\n"), None);
        assert_eq!(parse_command_v(b"\n"), None);
        assert_eq!(parse_command_v(b""), None);
    }

    #[test]
    fn unc_and_home_paths_convert_both_ways() {
        assert_eq!(
            unc_linux(r"\\wsl.localhost\Ubuntu\home\me\.codex\sessions").unwrap(),
            ("Ubuntu".to_string(), "/home/me/.codex/sessions".to_string())
        );
        assert_eq!(
            unc_linux(r"\\wsl$\Ubuntu\home\me").unwrap(),
            ("Ubuntu".to_string(), "/home/me".to_string())
        );
        assert_eq!(
            unc_linux(r"\\WSL.LOCALHOST\ubuntu\home\me").unwrap(),
            ("ubuntu".to_string(), "/home/me".to_string())
        );
        assert!(unc_linux(r"C:\Users\me").is_none());
        assert!(unc_linux("/home/me").is_none());
        assert_eq!(
            under_home(r"\\wsl.localhost\Ubuntu\home\me", "~/.codex/sessions").unwrap(),
            r"\\wsl.localhost\Ubuntu\home\me\.codex\sessions"
        );
        assert_eq!(
            under_home(r"\\wsl$\Debian\home\a", "~/.claude/projects").unwrap(),
            r"\\wsl$\Debian\home\a\.claude\projects"
        );
        assert_eq!(
            under_home(r"\\wsl.localhost\Ubuntu\home\me", "~/.grok/sessions").unwrap(),
            r"\\wsl.localhost\Ubuntu\home\me\.grok\sessions"
        );
        assert_eq!(
            under_home(r"\\wsl.localhost\Ubuntu\home\me", "~/.local/share/opencode").unwrap(),
            r"\\wsl.localhost\Ubuntu\home\me\.local\share\opencode"
        );
        assert!(under_home(r"\\wsl.localhost\Ubuntu\home\me", "/tmp").is_none());
    }

    #[test]
    fn shell_launch_converts_windows_paths_to_linux() {
        let launch = wsl_shell_launch("Ubuntu", "/home/me/proj", "claude --model 'x'").unwrap();
        assert_eq!(launch.program, "wsl.exe");
        assert_eq!(
            launch.args,
            vec![
                "-d".to_string(),
                "Ubuntu".to_string(),
                "--cd".to_string(),
                "/home/me/proj".to_string(),
                "--exec".to_string(),
                "bash".to_string(),
                "-lc".to_string(),
                "claude --model 'x'".to_string(),
            ]
        );
        assert!(launch.cwd.is_none());
        let idle = wsl_shell_launch("Ubuntu", "/mnt/c/Users/me/proj", "").unwrap();
        assert_eq!(
            idle.args,
            vec![
                "-d".to_string(),
                "Ubuntu".to_string(),
                "--cd".to_string(),
                "/mnt/c/Users/me/proj".to_string(),
            ]
        );
        let drive = wsl_shell_launch("Ubuntu", r"C:\Users\me\proj", "codex").unwrap();
        assert!(drive.args.windows(2).any(|pair| pair == ["--cd", "/mnt/c/Users/me/proj"]));
        assert!(drive.args.iter().all(|arg| !arg.contains('\\')));
        let unc = wsl_shell_launch("Ubuntu", r"\\wsl$\Ubuntu\home\me", "").unwrap();
        assert_eq!(
            unc.args,
            vec![
                "-d".to_string(),
                "Ubuntu".to_string(),
                "--cd".to_string(),
                "/home/me".to_string(),
            ]
        );
        assert_eq!(
            wsl_shell_launch("Ubuntu", r"\\wsl$\Debian\home\me", "codex").unwrap_err(),
            LocationError::Path(PathError::OtherDistro)
        );
    }

    #[test]
    fn any_program_uses_the_same_wsl_launcher() {
        let programs = [
            ("claude", &["-p"][..]),
            ("codex", &["app-server"][..]),
            ("opencode", &["acp"][..]),
            ("agy", &["acp"][..]),
            ("grok", &["agent", "--no-leader", "stdio"][..]),
        ];
        for (program, args) in programs {
            let launch = build_launch(
                &wsl("Ubuntu"),
                &spec(Some("/home/me/proj"), vec![], program, args),
                HostOs::Windows,
            )
            .unwrap();
            assert_eq!(launch.program, "wsl.exe");
            assert!(launch.args.windows(2).any(|pair| pair == ["--cd", "/home/me/proj"]));
            let at = launch.args.iter().position(|arg| arg == program).expect(program);
            let tail: Vec<&str> = launch.args[at + 1..].iter().map(String::as_str).collect();
            assert_eq!(tail, args);
            assert!(launch.cwd.is_none());
            assert!(launch.args.iter().all(|arg| !arg.contains(":\\")));
        }
    }

    #[test]
    fn invalid_program_is_not_looked_up() {
        assert!(find_program_in_wsl("codex;rm").is_none());
        assert!(find_program_in_wsl("-codex").is_none());
        assert!(find_program_in_wsl("").is_none());
    }

    #[cfg(not(windows))]
    #[test]
    fn unix_host_does_not_report_wsl_programs() {
        assert!(find_program_in_wsl("codex").is_none());
        assert!(find_program_in_wsl("sh").is_none());
    }

    #[test]
    fn location_json_and_start_params_without_location() {
        assert_eq!(
            serde_json::to_string(&Location::Native).unwrap(),
            r#"{"type":"native"}"#
        );
        let wsl = wsl("Ubuntu");
        assert_eq!(
            serde_json::to_string(&wsl).unwrap(),
            r#"{"type":"wsl","distro":"Ubuntu"}"#
        );
        let params = StartParams {
            project: None,
            side_session: false,
            account_profile: None,
            cwd: PathBuf::from("."),
            additional_folders: Vec::new(),
            model: None,
            permission_mode: PermissionMode::Supervised,
            initial_prompt: None,
            resume_native_id: None,
            service_tier: None,
            fork_from_native_id: None,
            effort: None,
            location: wsl,
        };
        let mut value = serde_json::to_value(&params).unwrap();
        assert_eq!(value["location"]["type"], "wsl");
        assert_eq!(value["location"]["distro"], "Ubuntu");
        value.as_object_mut().unwrap().remove("location");
        let back: StartParams = serde_json::from_value(value).unwrap();
        assert_eq!(back.location, Location::Native);
        let raw = r#"{
            "cwd": ".",
            "model": null,
            "permission_mode": "Supervised",
            "initial_prompt": null,
            "resume_native_id": null,
            "fork_from_native_id": null,
            "effort": null
        }"#;
        let back: StartParams = serde_json::from_str(raw).unwrap();
        assert_eq!(back.location, Location::Native);
    }
}
