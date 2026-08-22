use crate::{Error, Result};

/// Match `unix-path-resolve('/', input)` followed by Hyperdrive's optional
/// trailing slash removal.
pub(crate) fn normalize(input: &str, remove_slash: bool) -> Result<String> {
    let mut normalized = resolve_unix("/", input)?;
    if remove_slash && normalized.ends_with('/') {
        normalized.pop();
    }
    if normalized == "/" {
        return Err(Error::InvalidPath("/".into()));
    }
    Ok(normalized)
}

/// Match `unixPathResolve(base, target)` as used by JavaScript Hyperdrive when
/// following symlinks. Relative targets are resolved against the *entry key*,
/// not its dirname.
pub(crate) fn resolve(base: &str, target: &str) -> Result<String> {
    resolve_unix(base, target)
}

#[derive(Debug)]
struct ParsedPath<'a> {
    absolute: bool,
    names: Vec<&'a str>,
}

fn parse(input: &str) -> ParsedPath<'_> {
    let mut names: Vec<&str> = input.split(['/', '\\']).collect();
    let absolute = if names.len() > 1 && names[0].ends_with(':') {
        if names[0].len() == 2 || names[0] == "file:" {
            names = names.into_iter().skip(1).collect();
        } else {
            // Mirrors unix-path-resolve's handling of other URI schemes.
            names = names.into_iter().skip(3).collect();
        }
        true
    } else {
        input.starts_with('/') || input.starts_with('\\')
    };

    ParsedPath { absolute, names }
}

fn resolve_unix(base: &str, target: &str) -> Result<String> {
    let base = parse(base);
    let target = parse(target);

    if target.absolute {
        return resolve_names("/".to_string(), &target.names);
    }
    if !base.absolute {
        return Err(Error::InvalidPath(
            "one of the two paths must be absolute".into(),
        ));
    }

    let path = resolve_names("/".to_string(), &base.names)?;
    resolve_names(path, &target.names)
}

fn resolve_names(mut path: String, names: &[&str]) -> Result<String> {
    for name in names {
        match *name {
            "" | "." => {}
            ".." => {
                if path.len() == 1 {
                    return Err(Error::InvalidPath(
                        "path cannot be resolved, too many '..'".into(),
                    ));
                }
                match path.rfind('/') {
                    Some(0) | None => path.truncate(1),
                    Some(index) => path.truncate(index),
                }
            }
            name => {
                if path.len() == 1 {
                    path.push_str(name);
                } else {
                    path.push('/');
                    path.push_str(name);
                }
            }
        }
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_like_unix_path_resolve() {
        assert_eq!(normalize("a//b/../c", false).unwrap(), "/a/c");
        assert!(normalize("../../a", false).is_err());
        assert!(normalize("/", false).is_err());
        assert_eq!(normalize("/", true).unwrap(), "");
        assert_eq!(
            normalize(r"C:\examples\a.txt", false).unwrap(),
            "/examples/a.txt"
        );
        assert_eq!(
            normalize(r"\examples\a.txt", false).unwrap(),
            "/examples/a.txt"
        );
        assert_eq!(normalize("a\0b", false).unwrap(), "/a\0b");
        assert_eq!(normalize("file:///tmp/a", false).unwrap(), "/tmp/a");
        assert_eq!(normalize("https://example.com/a", false).unwrap(), "/a");
    }

    #[test]
    fn resolves_relative_links_against_the_entry_key() {
        assert_eq!(resolve("/a/link", "../b").unwrap(), "/a/b");
        assert_eq!(resolve("/a/link", "../../b").unwrap(), "/b");
        assert_eq!(resolve("/a/link", "/x").unwrap(), "/x");
    }
}
