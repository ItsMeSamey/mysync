use crate::{Error, Result};

pub(crate) fn normalize(input: &str, allow_root: bool) -> Result<String> {
    if input.as_bytes().contains(&0) {
        return Err(Error::InvalidPath("NUL bytes are not allowed".into()));
    }
    let unix = input.replace('\\', "/");
    let mut parts = Vec::new();
    for part in unix.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            value => parts.push(value),
        }
    }
    let normalized = format!("/{}", parts.join("/"));
    if normalized == "/" && !allow_root {
        return Err(Error::InvalidPath("/".into()));
    }
    Ok(normalized)
}

pub(crate) fn resolve(base: &str, target: &str) -> Result<String> {
    if target.starts_with('/') {
        return normalize(target, false);
    }
    let directory = base.rsplit_once('/').map_or("/", |(parent, _)| parent);
    normalize(&format!("{directory}/{target}"), false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_like_unix_paths() {
        assert_eq!(normalize("a//b/../c", false).unwrap(), "/a/c");
        assert_eq!(normalize("../../a", false).unwrap(), "/a");
        assert!(normalize("/", false).is_err());
        assert_eq!(normalize("/", true).unwrap(), "/");
    }

    #[test]
    fn resolves_relative_links() {
        assert_eq!(resolve("/a/link", "../b").unwrap(), "/b");
        assert_eq!(resolve("/a/link", "/x").unwrap(), "/x");
    }
}
