//! Discover explicit OpenSSH aliases. OpenSSH itself applies authentication and host settings.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Host {
    pub alias: String,
    pub hostname: String,
    pub user: Option<String>,
    pub port: u16,
    pub proxy_jump: Option<String>,
}

pub fn discover(home: &Path) -> std::io::Result<Vec<Host>> {
    let directory = home.join(".ssh");
    let path = directory.join("config");
    if !path.try_exists()? {
        return Ok(Vec::new());
    }
    let config = read(&path, home, &directory, &mut Vec::new())?;
    let mut seen = HashSet::new();
    Ok(config
        .aliases()
        .filter(|alias| valid_alias(alias) && seen.insert(alias.to_ascii_lowercase()))
        .map(|alias| {
            let mut settings = [None; 4];
            config.settings(alias, true, &mut settings);
            let [hostname, user, port, proxy_jump] = settings;
            Host {
                alias: alias.into(),
                hostname: hostname.unwrap_or(alias).replace("%h", alias),
                user: user.map(str::to_owned),
                port: port.and_then(|value| value.parse().ok()).unwrap_or(22),
                proxy_jump: proxy_jump
                    .filter(|value| !value.eq_ignore_ascii_case("none"))
                    .map(str::to_owned),
            }
        })
        .collect())
}

impl Host {
    /// Keep the parsed config as a fallback when OpenSSH cannot report its settings.
    pub fn with_effective_settings(self) -> Self {
        effective(&self.alias).unwrap_or(self)
    }
}

pub fn resolve(alias: &str) -> Option<Host> {
    effective(alias).or_else(|| {
        discover(&crate::sys::home_dir()).ok()?.into_iter()
            .find(|host| host.alias.eq_ignore_ascii_case(alias))
    })
}

fn effective(alias: &str) -> Option<Host> {
    if !valid_alias(alias) {
        return None;
    }
    let output = crate::sys::cmd("ssh")
        .args(["-G", "--", alias])
        .stdin(std::process::Stdio::null())
        .output().ok()?;
    if !output.status.success() {
        return None;
    }
    parse_effective(alias, &String::from_utf8(output.stdout).ok()?)
}

fn parse_effective(alias: &str, output: &str) -> Option<Host> {
    let mut settings = [None; 4];
    for (key, value) in output.lines().filter_map(|line| line.split_once(' ')) {
        if let Some(index) = ["hostname", "user", "port", "proxyjump"].iter().position(|name| *name == key) {
            settings[index] = Some(value);
        }
    }
    let [hostname, user, port, proxy_jump] = settings;
    Some(Host {
        alias: alias.into(),
        hostname: hostname?.into(),
        user: user.map(str::to_owned),
        port: port?.parse().ok()?,
        proxy_jump: proxy_jump.filter(|value| !value.eq_ignore_ascii_case("none")).map(str::to_owned),
    })
}

/// Aliases are passed as one OpenSSH argument, never as options or token expansions.
pub fn valid_alias(alias: &str) -> bool {
    !alias.is_empty()
        && !alias.starts_with('-')
        && alias
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

struct Config(Vec<Directive>);

enum Directive {
    Host(Vec<String>),
    Match,
    Include(Config),
    Setting(usize, String),
}

impl Config {
    fn visit_aliases<'a>(&'a self, aliases: &mut Vec<&'a str>) {
        for directive in &self.0 {
            match directive {
                Directive::Host(patterns) => aliases.extend(patterns.iter().map(String::as_str)),
                Directive::Include(config) => config.visit_aliases(aliases),
                _ => {}
            }
        }
    }

    fn aliases(&self) -> impl Iterator<Item = &str> {
        let mut aliases = Vec::new();
        self.visit_aliases(&mut aliases);
        aliases.into_iter()
    }

    fn settings<'a>(&'a self, alias: &str, mut active: bool, out: &mut [Option<&'a str>; 4]) {
        for directive in &self.0 {
            match directive {
                Directive::Host(patterns) => {
                    let matches = |pattern: &str| {
                        wildcard(&pattern.to_ascii_lowercase(), &alias.to_ascii_lowercase())
                    };
                    active = patterns.iter().any(|pattern| matches(pattern))
                        && !patterns
                            .iter()
                            .any(|pattern| pattern.strip_prefix('!').is_some_and(matches));
                }
                Directive::Match => active = false,
                Directive::Include(config) if active => config.settings(alias, active, out),
                Directive::Setting(index, value) if active => {
                    out[*index].get_or_insert(value);
                }
                _ => {}
            }
        }
    }
}

fn read(
    path: &Path,
    home: &Path,
    directory: &Path,
    stack: &mut Vec<PathBuf>,
) -> std::io::Result<Config> {
    let canonical = path.canonicalize()?;
    if stack.len() >= 16 || stack.contains(&canonical) {
        return Ok(Config(Vec::new()));
    }
    let source = fs::read_to_string(path)?;
    stack.push(canonical);
    let mut directives = Vec::new();
    for line in source.lines() {
        let line = line.trim_start();
        let key_end = line
            .find(|ch: char| ch.is_whitespace() || ch == '=')
            .unwrap_or(line.len());
        let (key, rest) = line.split_at(key_end);
        let rest = rest.trim_start();
        let words = words(rest.strip_prefix('=').unwrap_or(rest));
        match key.to_ascii_lowercase().as_str() {
            "host" => directives.push(Directive::Host(words)),
            "match" => directives.push(Directive::Match),
            "include" => {
                for word in words {
                    let pattern = word
                        .strip_prefix("~/")
                        .map_or_else(|| directory.join(&word), |word| home.join(word));
                    for file in expand(&pattern)? {
                        directives.push(Directive::Include(read(&file, home, directory, stack)?));
                    }
                }
            }
            key => {
                if let Some(index) = ["hostname", "user", "port", "proxyjump"]
                    .iter()
                    .position(|name| *name == key)
                {
                    if let Some(value) = words.into_iter().next() {
                        directives.push(Directive::Setting(index, value));
                    }
                }
            }
        }
    }
    stack.pop();
    Ok(Config(directives))
}

fn words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => word.extend(chars.next()),
            ch if quote == Some(ch) => quote = None,
            ch if quote.is_some() => word.push(ch),
            '"' | '\'' => quote = Some(ch),
            '#' => break,
            ch if ch.is_whitespace() => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            ch => word.push(ch),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

fn expand(pattern: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut paths = vec![PathBuf::new()];
    for part in pattern.components() {
        let part = part.as_os_str();
        let name = part.to_string_lossy();
        if name.contains(['*', '?']) {
            let mut matches = Vec::new();
            for path in paths {
                let dir = match fs::read_dir(path) {
                    Ok(dir) => dir,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                };
                for entry in dir {
                    let entry = entry?;
                    let filename = entry.file_name();
                    let filename = filename.to_string_lossy();
                    if (!filename.starts_with('.') || name.starts_with('.'))
                        && wildcard(&name, &filename)
                    {
                        matches.push(entry.path());
                    }
                }
            }
            paths = matches;
        } else {
            for path in &mut paths {
                path.push(part);
            }
        }
    }
    paths.retain(|path| path.is_file());
    paths.sort();
    Ok(paths)
}

fn wildcard(pattern: &str, value: &str) -> bool {
    let pattern = pattern.as_bytes();
    let value = value.as_bytes();
    let (mut p, mut v, mut star) = (0, 0, None);
    while v < value.len() {
        match pattern.get(p) {
            Some(b'*') => {
                star = Some((p + 1, v));
                p += 1;
            }
            Some(&byte) if byte == b'?' || byte == value[v] => {
                p += 1;
                v += 1;
            }
            _ => {
                let Some((after_star, consumed)) = star else {
                    return false;
                };
                (p, v) = (after_star, consumed + 1);
                star = Some((p, v));
            }
        }
    }
    pattern[p..].iter().all(|byte| *byte == b'*')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_proxy_jump_overrides_the_static_candidate() {
        let host = parse_effective("lab", "host lab
hostname lab.internal
user dev
port 2200
proxyjump bastion-a,bastion-b
").unwrap();
        assert_eq!(host.proxy_jump.as_deref(), Some("bastion-a,bastion-b"));
        assert_eq!(host.hostname, "lab.internal");
        assert_eq!(host.port, 2200);
        let cleared = parse_effective("lab", "hostname lab
port 22
proxyjump none
").unwrap();
        assert_eq!(cleared.proxy_jump, None);
        let absent = parse_effective("lab", "hostname lab
port 22
").unwrap();
        assert_eq!(absent.proxy_jump, None);
    }

    #[test]
    fn discovers_includes_and_proxy_jump_without_pattern_or_option_aliases() {
        let home = tempfile::tempdir().unwrap();
        let ssh = home.path().join(".ssh");
        fs::create_dir_all(ssh.join("conf d")).unwrap();
        fs::write(ssh.join("config"), "Include \"conf d/*.conf\" # sorted\nHost * !private\n User default\nHost private -option lab* lab?\n HostName %h.example\n").unwrap();
        fs::write(ssh.join("conf d/01.conf"), "Include ~/.ssh/config\nHost work jump\n HostName=server.example\n User 'dev' # comment\n Port 2222\n ProxyJump dev@jump:2200,edge\n").unwrap();
        fs::write(ssh.join("conf d/02.conf"), "Host work\n Port 9999\n").unwrap();
        let hosts = discover(home.path()).unwrap();
        assert_eq!(
            hosts
                .iter()
                .map(|host| host.alias.as_str())
                .collect::<Vec<_>>(),
            ["work", "jump", "private"]
        );
        assert_eq!(
            hosts[0],
            Host {
                alias: "work".into(),
                hostname: "server.example".into(),
                user: Some("dev".into()),
                port: 2222,
                proxy_jump: Some("dev@jump:2200,edge".into()),
            }
        );
        assert_eq!(hosts[2].hostname, "private.example");
        assert_eq!(hosts[2].user, None);
        assert!(!valid_alias("-oProxyCommand"));
    }
}
