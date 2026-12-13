//! 文件夹独立递归开关与后缀筛选规则（延续经验证的严格规范化契约）。

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

const MAX_EXTENSIONS_INPUT_BYTES: usize = 32 * 1024;
const MAX_EXTENSION_CHARS: usize = 64;
const MAX_EXTENSION_BYTES: usize = 128;
const MAX_EXTENSION_COUNT: usize = 128;

/// 单个文件夹源的独立枚举与后缀筛选配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectoryOptions {
    /// 是否包含子文件夹（递归枚举）。
    pub recursive: bool,
    /// `None` 表示匹配所有带扩展名的文件；`Some(vec)` 仅匹配列表内的小写扩展名。
    pub extensions: Option<Vec<String>>,
    /// 是否包含无后缀文件（如 `Makefile`、`.gitignore` 等点文件）。
    pub include_extensionless: bool,
}

impl Default for DirectoryOptions {
    fn default() -> Self {
        Self {
            recursive: true,
            extensions: None,
            include_extensionless: true,
        }
    }
}

impl DirectoryOptions {
    /// 仅当前目录（不含子文件夹）、匹配所有文件。
    pub fn shallow() -> Self {
        Self {
            recursive: false,
            extensions: None,
            include_extensionless: true,
        }
    }

    /// 规范化并校验后缀规则（去重、小写、排序、检查字符与长度边界）。
    pub fn canonicalized(&self) -> Result<Self> {
        let extensions = match &self.extensions {
            None => None,
            Some(list) => {
                if list.len() > MAX_EXTENSION_COUNT {
                    bail!("后缀筛选数量超出上限（最多 {} 项）", MAX_EXTENSION_COUNT);
                }
                let mut set = BTreeSet::new();
                for raw in list {
                    let clean = canonical_extension(raw)?;
                    set.insert(clean);
                }
                if set.len() > MAX_EXTENSION_COUNT {
                    bail!("后缀筛选数量超出上限（最多 {} 项）", MAX_EXTENSION_COUNT);
                }
                Some(set.into_iter().collect())
            }
        };
        Ok(Self {
            recursive: self.recursive,
            extensions,
            include_extensionless: self.include_extensionless,
        })
    }

    /// 判断给定文件路径是否满足后缀筛选规则（假定已规范化）。
    pub fn matches_file(&self, path: &Path) -> bool {
        let ext = final_extension_lower(path);
        match ext {
            None => self.include_extensionless,
            Some(e) => match &self.extensions {
                None => true,
                Some(allowed) => allowed.iter().any(|item| item == &e),
            },
        }
    }

    /// 判断是否启用了后缀过滤（过滤了部分文件）。
    pub fn is_filtered(&self) -> bool {
        self.extensions.is_some() || !self.include_extensionless
    }
}

/// 从文件名提取最终扩展名（小写）。`.hidden` 视为无后缀；`a.tar.gz` 返回 `Some("gz")`。
pub fn final_extension_lower(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let dot = name.rfind('.')?;
    if dot == 0 || dot + 1 >= name.len() {
        return None;
    }
    Some(name[dot + 1..].to_ascii_lowercase())
}

fn canonical_extension(token: &str) -> Result<String> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        bail!("后缀筛选包含空项");
    }
    let without_dot = trimmed.strip_prefix('.').unwrap_or(trimmed);
    if without_dot.is_empty() {
        bail!("无效后缀：{trimmed:?}");
    }
    if without_dot.chars().count() > MAX_EXTENSION_CHARS || without_dot.len() > MAX_EXTENSION_BYTES
    {
        bail!("后缀过长：{trimmed:?}");
    }
    if !without_dot
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        bail!("后缀仅允许字母、数字、下划线和短横线：{trimmed:?}");
    }
    Ok(without_dot.to_ascii_lowercase())
}

/// 解析逗号、分号或空白分隔的后缀字符串，返回规范化（小写、排序、去重）列表。
/// 空输入返回空 `Vec`。
pub fn parse_extensions(input: &str) -> Result<Vec<String>> {
    if input.len() > MAX_EXTENSIONS_INPUT_BYTES {
        bail!(
            "后缀筛选输入超过最大长度 {} 字节",
            MAX_EXTENSIONS_INPUT_BYTES
        );
    }
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    let mut tokens = Vec::new();
    for group in trimmed.split([',', ';']) {
        let g = group.trim();
        if g.is_empty() {
            bail!("后缀筛选存在空逗号/分号分隔项");
        }
        for tok in g.split_whitespace() {
            tokens.push(tok.to_string());
        }
    }

    let mut set = BTreeSet::new();
    for tok in tokens {
        let clean = canonical_extension(&tok)?;
        set.insert(clean);
        if set.len() > MAX_EXTENSION_COUNT {
            bail!("后缀筛选数量超出上限（最多 {} 项）", MAX_EXTENSION_COUNT);
        }
    }
    Ok(set.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_extensions_normalizes_and_dedups() {
        let got = parse_extensions(" .ZIP, jpg ; PNG   tar ").unwrap();
        assert_eq!(got, vec!["jpg", "png", "tar", "zip"]);
        assert!(parse_extensions("   ").unwrap().is_empty());
    }

    #[test]
    fn parse_extensions_rejects_invalid_tokens() {
        assert!(parse_extensions("jpg,,png").is_err());
        assert!(parse_extensions("jpg,").is_err());
        assert!(parse_extensions("tar.gz").is_err());
        assert!(parse_extensions("*.zip").is_err());
        assert!(parse_extensions("a/b").is_err());
        assert!(parse_extensions("c:zip").is_err());
    }

    #[test]
    fn matches_file_handles_hidden_and_multi_dot() {
        let opts = DirectoryOptions {
            recursive: true,
            extensions: Some(vec!["gz".into(), "zip".into()]),
            include_extensionless: false,
        };
        assert!(opts.matches_file(Path::new("a.tar.gz")));
        assert!(opts.matches_file(Path::new("A.ZIP")));
        assert!(!opts.matches_file(Path::new(".hidden")));
        assert!(!opts.matches_file(Path::new("Makefile")));
        assert!(!opts.matches_file(Path::new("readme.txt")));

        let allow_extless = DirectoryOptions {
            include_extensionless: true,
            ..opts
        };
        assert!(allow_extless.matches_file(Path::new(".hidden")));
        assert!(allow_extless.matches_file(Path::new("Makefile")));
    }
}
