use syn::{Attribute, LitStr, Path};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenameAll {
    Lower,
    Upper,
    Snake,
    ScreamingSnake,
    Kebab,
    Camel,
    Pascal,
}

impl RenameAll {
    fn parse(s: &LitStr) -> syn::Result<Self> {
        Ok(match s.value().as_str() {
            "lowercase" => Self::Lower,
            "UPPERCASE" => Self::Upper,
            "snake_case" => Self::Snake,
            "SCREAMING_SNAKE_CASE" => Self::ScreamingSnake,
            "kebab-case" => Self::Kebab,
            "camelCase" => Self::Camel,
            "PascalCase" => Self::Pascal,
            _ => return Err(syn::Error::new_spanned(s, "unknown rename_all value")),
        })
    }

    pub fn apply(self, ident: &str) -> String {
        let words = split_words(ident);
        match self {
            Self::Lower => ident.to_lowercase(),
            Self::Upper => ident.to_uppercase(),
            Self::Snake => words.join("_").to_lowercase(),
            Self::ScreamingSnake => words.join("_").to_uppercase(),
            Self::Kebab => words.join("-").to_lowercase(),
            Self::Camel | Self::Pascal => {
                let mut out = String::new();
                for (i, w) in words.iter().enumerate() {
                    let w = w.to_lowercase();
                    if i == 0 && self == Self::Camel {
                        out.push_str(&w);
                    } else {
                        let mut c = w.chars();
                        if let Some(f) = c.next() {
                            out.extend(f.to_uppercase());
                            out.push_str(c.as_str());
                        }
                    }
                }
                out
            }
        }
    }
}

/// Split an identifier into words: at `_`/`-`, before an uppercase letter that follows a
/// lowercase one or a digit, and before the last capital of an acronym (`HTTPServer` is
/// `HTTP`, `Server`).
fn split_words(ident: &str) -> Vec<String> {
    let chars: Vec<char> = ident.trim_start_matches("r#").chars().collect();
    let mut words = Vec::new();
    let mut cur = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if c == '_' || c == '-' {
            if !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
            continue;
        }
        if c.is_uppercase() && i > 0 && !cur.is_empty() {
            let after_upper = chars[i - 1].is_uppercase();
            let before_lower = chars.get(i + 1).is_some_and(|n| n.is_lowercase());
            if !after_upper || before_lower {
                words.push(std::mem::take(&mut cur));
            }
        }
        cur.push(c);
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

#[derive(Default)]
pub struct ContainerAttrs {
    pub rename_all: Option<RenameAll>,
}

#[derive(Default)]
pub struct FieldAttrs {
    pub rename: Option<String>,
    pub default: bool,
    pub flatten: bool,
    pub skip: bool,
    pub json: bool,
    pub try_from: Option<Path>,
}

/// Store `value` in `slot`, refusing a second value: silently keeping the last one would hide
/// a mistake (often a merge leftover).
fn set_once<T>(slot: &mut Option<T>, value: T, meta: &syn::meta::ParseNestedMeta<'_>, name: &str) -> syn::Result<()> {
    if slot.is_some() {
        return Err(meta.error(format!("`{name}` given twice")));
    }
    *slot = Some(value);
    Ok(())
}

/// Set a flag, refusing a repeated one.
fn set_flag(flag: &mut bool, meta: &syn::meta::ParseNestedMeta<'_>, name: &str) -> syn::Result<()> {
    if *flag {
        return Err(meta.error(format!("`{name}` given twice")));
    }
    *flag = true;
    Ok(())
}

pub fn container_attrs(attrs: &[Attribute]) -> syn::Result<ContainerAttrs> {
    let mut out = ContainerAttrs::default();
    for attr in attrs.iter().filter(|a| a.path().is_ident("tisqlx")) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("rename_all") {
                let rule = RenameAll::parse(&meta.value()?.parse()?)?;
                set_once(&mut out.rename_all, rule, &meta, "rename_all")?;
            } else {
                return Err(meta.error("unknown tisqlx container attribute"));
            }
            Ok(())
        })?;
    }
    Ok(out)
}

/// Variant attributes of `#[derive(Type)]` enums: only `rename`.
pub fn variant_rename(attrs: &[Attribute]) -> syn::Result<Option<String>> {
    let mut rename = None;
    for attr in attrs.iter().filter(|a| a.path().is_ident("tisqlx")) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("rename") {
                let name = meta.value()?.parse::<LitStr>()?.value();
                set_once(&mut rename, name, &meta, "rename")
            } else {
                Err(meta.error("unknown tisqlx variant attribute (expected `rename`)"))
            }
        })?;
    }
    Ok(rename)
}

pub fn field_attrs(attrs: &[Attribute]) -> syn::Result<FieldAttrs> {
    let mut out = FieldAttrs::default();
    for attr in attrs.iter().filter(|a| a.path().is_ident("tisqlx")) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("rename") {
                let name = meta.value()?.parse::<LitStr>()?.value();
                set_once(&mut out.rename, name, &meta, "rename")?;
            } else if meta.path.is_ident("default") {
                set_flag(&mut out.default, &meta, "default")?;
            } else if meta.path.is_ident("flatten") {
                set_flag(&mut out.flatten, &meta, "flatten")?;
            } else if meta.path.is_ident("skip") {
                set_flag(&mut out.skip, &meta, "skip")?;
            } else if meta.path.is_ident("json") {
                set_flag(&mut out.json, &meta, "json")?;
            } else if meta.path.is_ident("try_from") {
                let ty = meta.value()?.parse::<LitStr>()?.parse()?;
                set_once(&mut out.try_from, ty, &meta, "try_from")?;
            } else {
                return Err(meta.error("unknown tisqlx field attribute"));
            }
            Ok(())
        })?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename() {
        assert_eq!(RenameAll::Snake.apply("userId"), "user_id");
        assert_eq!(RenameAll::Camel.apply("user_id"), "userId");
        assert_eq!(RenameAll::Pascal.apply("user_id"), "UserId");
        assert_eq!(RenameAll::ScreamingSnake.apply("InProgress"), "IN_PROGRESS");
        assert_eq!(RenameAll::Kebab.apply("InProgress"), "in-progress");
        assert_eq!(RenameAll::Lower.apply("InProgress"), "inprogress");
        assert_eq!(RenameAll::Upper.apply("in_progress"), "IN_PROGRESS");
    }

    #[test]
    fn acronyms_are_one_word() {
        assert_eq!(RenameAll::Snake.apply("HTTPServer"), "http_server");
        assert_eq!(RenameAll::Snake.apply("UserID"), "user_id");
        assert_eq!(RenameAll::Snake.apply("ID"), "id");
        assert_eq!(RenameAll::Kebab.apply("Sha256Sum"), "sha256-sum");
        assert_eq!(RenameAll::Camel.apply("HTTPServer"), "httpServer");
        assert_eq!(RenameAll::Pascal.apply("r#type"), "Type");
        assert_eq!(RenameAll::Snake.apply("A"), "a");
        assert_eq!(RenameAll::Snake.apply("AB_c"), "ab_c");
    }
}
