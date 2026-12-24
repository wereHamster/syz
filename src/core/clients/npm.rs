use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use semver::Version;
use serde::Deserialize;
use std::collections::HashMap;

#[derive(Debug, Deserialize, Clone)]
pub struct RegistryResponse {
    #[allow(dead_code)]
    pub name: String,
    #[serde(rename = "dist-tags")]
    pub dist_tags: HashMap<String, String>,
    pub time: HashMap<String, String>,
    pub repository: Option<serde_json::Value>,
}

use crate::core::{
    engine::VersionData,
    http_agent::HttpAgent,
    version_resolver::{resolve_updates, AvailableRelease},
};

#[derive(Clone)]
pub struct Npm {
    agent: HttpAgent,
}

impl Npm {
    pub fn new(agent: HttpAgent) -> Self {
        Self { agent }
    }

    pub async fn resolve_mature_version(
        &self,
        package: &str,
        vulnerable_constraints: &[String],
        installed: &[Version],
        minimum_release_age: Option<chrono::Duration>,
    ) -> Result<crate::core::version_resolver::MatureResolution> {
        let response = self.get_registry_response(package).await?;

        // The npm registry sometimes uses spaces in constraints (e.g. ">=4.17.21 <5.0.0")
        // but the Rust `semver` crate expects commas.
        let mut parsed_reqs = Vec::new();
        for constraint in vulnerable_constraints {
            let cleaned_constraint = constraint.replace(" ", ", ");
            let req = semver::VersionReq::parse(&cleaned_constraint).map_err(|e| {
                anyhow::anyhow!("Failed to parse constraint '{}': {}", cleaned_constraint, e)
            })?;
            parsed_reqs.push(req);
        }

        let mut available_releases = Vec::new();

        for (version_str, time_str) in &response.time {
            // Skip metadata keys in the time object
            if version_str == "modified" || version_str == "created" || version_str == "unpublished"
            {
                continue;
            }

            let parsed_time = match DateTime::parse_from_rfc3339(time_str) {
                Ok(t) => t.with_timezone(&Utc),
                Err(_) => continue, // Skip if time is unparseable
            };

            if let Ok(ver) = Version::parse(version_str) {
                if ver.pre.is_empty() {
                    available_releases.push(crate::core::version_resolver::AvailableRelease {
                        version: ver,
                        published_at: parsed_time,
                    });
                }
            }
        }

        let resolution = crate::core::version_resolver::resolve_mature_versions(
            &parsed_reqs,
            installed,
            &available_releases,
            minimum_release_age,
        );

        Ok(resolution)
    }

    /// Publish time of every version of `package`, keyed by version.
    pub async fn get_publish_times(&self, package: &str) -> Result<HashMap<String, DateTime<Utc>>> {
        let response = self.get_registry_response(package).await?;

        Ok(response
            .time
            .iter()
            .filter(|(version, _)| Version::parse(version).is_ok())
            .filter_map(|(version, time)| {
                DateTime::parse_from_rfc3339(time)
                    .ok()
                    .map(|t| (version.clone(), t.with_timezone(&Utc)))
            })
            .collect())
    }

    async fn get_registry_response(&self, package: &str) -> Result<RegistryResponse> {
        let url = format!("https://registry.npmjs.org/{}", package);
        let response: RegistryResponse = self.agent.json(&url).await?;
        Ok(response)
    }

    pub async fn get_release_history(
        &self,
        package: &str,
        current: &str,
        target: &str,
    ) -> Result<Vec<crate::core::engine::Release>> {
        let response = self.get_registry_response(package).await?;

        let current_ver = semver::Version::parse(current.trim_start_matches(['^', '~', '=', 'v']))
            .context("Failed to parse current version")?;
        let target_ver = semver::Version::parse(target.trim_start_matches(['^', '~', '=', 'v']))
            .context("Failed to parse target version")?;

        let mut releases = Vec::new();

        for (version_str, time_str) in &response.time {
            // Ignore npm tags like 'created', 'modified'
            if version_str == "created" || version_str == "modified" {
                continue;
            }

            if let Ok(ver) = semver::Version::parse(version_str) {
                if ver >= current_ver && ver <= target_ver {
                    if let Ok(publish_time) = chrono::DateTime::parse_from_rfc3339(time_str) {
                        releases.push(crate::core::engine::Release {
                            version: version_str.clone(),
                            publish_time: publish_time.with_timezone(&chrono::Utc),
                        });
                    }
                }
            }
        }

        releases.sort_by_key(|r| std::cmp::Reverse(r.publish_time));

        Ok(releases)
    }

    pub async fn get_package_info(
        &self,
        package: &str,
    ) -> Result<crate::core::engine::PackageInfo> {
        let response = self.get_registry_response(package).await?;

        let repo_directory = response.repository.as_ref().and_then(repository_directory);

        let repo_url = response.repository.as_ref().and_then(repository_url);

        Ok(crate::core::engine::PackageInfo {
            repo_url,
            repo_directory,
        })
    }

    pub async fn get_versions(
        &self,
        package: &str,
        current_version: Option<&str>,
        minimum_release_age: Option<chrono::Duration>,
    ) -> Result<VersionData> {
        let response = self.get_registry_response(package).await?;

        let repo_url = response.repository.as_ref().and_then(repository_url);

        let current_version = match current_version {
            Some(v) => v,
            None => {
                return Ok(VersionData {
                    target_minor: None,
                    target_major: None,
                    head_minor: None,
                    head_major: None,
                    repo_url,
                })
            }
        };

        let latest_absolute = response
            .dist_tags
            .get("latest")
            .cloned()
            .context("No 'latest' tag found in registry response")?;

        let latest_absolute_ver =
            Version::parse(&latest_absolute).context("Failed to parse latest version as semver")?;

        let current_ver =
            Version::parse(current_version).context("Failed to parse current version")?;

        let mut available_releases = Vec::new();

        for (version_str, time_str) in &response.time {
            // Skip metadata keys in the time object
            if version_str == "modified" || version_str == "created" || version_str == "unpublished"
            {
                continue;
            }

            let parsed_time = match DateTime::parse_from_rfc3339(time_str) {
                Ok(t) => t.with_timezone(&Utc),
                Err(_) => continue, // Skip if time is unparseable
            };

            if let Ok(ver) = Version::parse(version_str) {
                if package == "@types/node" && ver.major % 2 != 0 && ver.major != current_ver.major
                {
                    continue;
                }

                // Ensure we only look at versions that are <= the latest absolute version
                // to prevent picking up newer versions from other tags (e.g. beta, next)
                if ver <= latest_absolute_ver && ver.pre.is_empty() {
                    available_releases.push(AvailableRelease {
                        version: ver,
                        published_at: parsed_time,
                    });
                }
            }
        }

        let resolution = resolve_updates(&current_ver, &available_releases, minimum_release_age);

        Ok(VersionData {
            target_minor: resolution.minor.target.map(|v| v.to_string()),
            target_major: resolution.major.target.map(|v| v.to_string()),
            head_minor: resolution.minor.head.map(|v| v.to_string()),
            head_major: resolution.major.head.map(|v| v.to_string()),
            repo_url,
        })
    }
}

/// The normalized URL of a package.json `repository`, in its string or object form.
fn repository_url(repository: &serde_json::Value) -> Option<String> {
    repository
        .as_str()
        .or_else(|| repository.get("url")?.as_str())
        .map(clean_repo_url)
}

/// Expands npm's GitHub shorthands, `owner/repo` and `github:owner/repo`.
fn expand_github_shorthand(url: &str) -> Option<String> {
    let path = url.strip_prefix("github:").unwrap_or(url);
    let (owner, repo) = path.split_once('/')?;
    let is_owner = !owner.is_empty()
        && owner
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    let is_repo = !repo.is_empty() && !repo.split('#').next()?.contains('/');
    (is_owner && is_repo).then(|| format!("https://github.com/{owner}/{repo}"))
}

fn clean_repo_url(url: &str) -> String {
    let mut clean_url = expand_github_shorthand(url).unwrap_or_else(|| url.to_string());
    if clean_url.starts_with("git+") {
        clean_url = clean_url[4..].to_string();
    }
    if clean_url.starts_with("git://") {
        clean_url = clean_url.replace("git://", "https://");
    }
    if clean_url.starts_with("ssh://git@") {
        clean_url = clean_url.replace("ssh://git@", "https://");
    }
    if clean_url.starts_with("git@github.com:") {
        clean_url = clean_url.replace("git@github.com:", "https://github.com/");
    }
    if clean_url.ends_with(".git") {
        clean_url = clean_url[..clean_url.len() - 4].to_string();
    }

    // Extract base github.com owner/repo and discard paths/fragments/query
    if clean_url.contains("github.com/") {
        let parts: Vec<&str> = clean_url.split("github.com/").collect();
        if parts.len() == 2 {
            let mut sub_parts = parts[1].split(['/', '#', '?']);
            let owner = sub_parts.next().unwrap_or("");
            let repo = sub_parts.next().unwrap_or("");
            if !owner.is_empty() && !repo.is_empty() {
                let mut base = format!("{}github.com/{}/{}", parts[0], owner, repo);
                if base.ends_with(".git") {
                    base = base[..base.len() - 4].to_string();
                }
                clean_url = base;
            }
        }
    }

    clean_url
}

/// The `directory` of a package.json `repository` object: where in the repository a package
/// published from a monorepo lives. The string form of `repository` has no directory.
fn repository_directory(repository: &serde_json::Value) -> Option<String> {
    let directory = repository.get("directory")?.as_str()?;
    let directory = directory.trim_start_matches("./").trim_matches('/');
    (!directory.is_empty()).then(|| directory.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repository_url_expands_github_shorthands() {
        for repository in [
            serde_json::json!("vercel/next.js"),
            serde_json::json!("github:vercel/next.js"),
            serde_json::json!("vercel/next.js#canary"),
            serde_json::json!({ "url": "vercel/next.js", "directory": "packages/next-mdx" }),
            serde_json::json!({ "type": "git", "url": "git+https://github.com/vercel/next.js.git" }),
            serde_json::json!({ "type": "git", "url": "https://github.com/vercel/next.js" }),
        ] {
            assert_eq!(
                repository_url(&repository).as_deref(),
                Some("https://github.com/vercel/next.js"),
                "{repository}"
            );
        }
    }

    #[test]
    fn repository_url_leaves_other_hosts_alone() {
        for url in [
            "gitlab:owner/repo",
            "gist:11081aaa281",
            "gitlab.com/owner/repo",
            "https://gitlab.com/owner/repo",
        ] {
            assert_eq!(
                repository_url(&serde_json::json!(url)).as_deref(),
                Some(url)
            );
        }
    }

    #[test]
    fn next_js_packages_share_a_group() {
        for url in ["vercel/next.js", "https://github.com/vercel/next.js"] {
            let package_info = crate::core::engine::PackageInfo {
                repo_url: repository_url(&serde_json::json!({ "url": url })),
                repo_directory: None,
            };
            assert_eq!(
                crate::core::engine::groups::get_group(&package_info).as_deref(),
                Some("Next.js"),
                "{url}"
            );
        }
    }

    #[test]
    fn repository_directory_is_read_from_the_object_form() {
        let repository = serde_json::json!({
            "type": "git",
            "url": "git+https://github.com/radix-ui/primitives.git",
            "directory": "packages/react/tooltip"
        });
        assert_eq!(
            repository_directory(&repository).as_deref(),
            Some("packages/react/tooltip")
        );
        assert_eq!(
            repository_directory(&serde_json::json!({ "directory": "./packages/a/" })).as_deref(),
            Some("packages/a")
        );
    }

    #[test]
    fn repository_without_directory_has_none() {
        for repository in [
            serde_json::json!("github:webpro-nl/knip"),
            serde_json::json!({ "type": "git", "url": "https://github.com/webpro-nl/knip" }),
            serde_json::json!({ "directory": "" }),
            serde_json::json!({ "directory": 1 }),
        ] {
            assert_eq!(repository_directory(&repository), None, "{repository}");
        }
    }
}
