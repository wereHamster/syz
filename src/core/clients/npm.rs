use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use semver::{Version, VersionReq};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Deserialize, Clone)]
pub struct RegistryResponse {
    #[allow(dead_code)]
    pub name: String,
    #[serde(rename = "dist-tags")]
    pub dist_tags: HashMap<String, String>,
    pub time: HashMap<String, String>,
    #[serde(default)]
    versions: HashMap<String, VersionManifest>,
    pub repository: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize, Clone)]
struct VersionManifest {
    /// Usually the deprecation message, but some packages publish a boolean. An empty message
    /// means the deprecation was lifted.
    #[serde(default)]
    deprecated: serde_json::Value,
}

impl VersionManifest {
    fn is_deprecated(&self) -> bool {
        match &self.deprecated {
            serde_json::Value::String(message) => !message.is_empty(),
            serde_json::Value::Bool(deprecated) => *deprecated,
            _ => false,
        }
    }
}

struct PublishedRelease {
    version: Version,
    published_at: DateTime<Utc>,
    deprecated: bool,
}

impl From<PublishedRelease> for AvailableRelease {
    fn from(release: PublishedRelease) -> Self {
        Self {
            version: release.version,
            published_at: release.published_at,
        }
    }
}

impl RegistryResponse {
    /// The releases that can be installed. Unpublished versions keep their entry in `time`, but
    /// not in `versions`.
    fn releases(&self) -> impl Iterator<Item = PublishedRelease> + '_ {
        self.versions.iter().filter_map(|(version, manifest)| {
            Some(PublishedRelease {
                version: Version::parse(version).ok()?,
                published_at: DateTime::parse_from_rfc3339(self.time.get(version)?)
                    .ok()?
                    .with_timezone(&Utc),
                deprecated: manifest.is_deprecated(),
            })
        })
    }

    fn update_candidates(
        &self,
        package: &str,
        current: &Version,
        latest: &Version,
    ) -> Vec<AvailableRelease> {
        self.releases()
            .filter(|release| !release.deprecated && release.version.pre.is_empty())
            // Newer versions than `latest` belong to other tags (e.g. beta, next).
            .filter(|release| release.version <= *latest)
            .filter(|release| {
                package != "@types/node"
                    || release.version.major % 2 == 0
                    || release.version.major == current.major
            })
            .map(AvailableRelease::from)
            .collect()
    }

    /// Falls back to deprecated releases on release lines that have no other fix: maintainers
    /// often deprecate a whole line, and its last release is still better than a vulnerable one.
    fn resolve_fixes(
        &self,
        vulnerable: &[VersionReq],
        installed: &[Version],
        minimum_release_age: Option<chrono::Duration>,
    ) -> MatureResolution {
        let (deprecated, supported): (Vec<_>, Vec<_>) = self
            .releases()
            .filter(|release| release.version.pre.is_empty())
            .partition(|release| release.deprecated);
        let resolve = |releases: Vec<PublishedRelease>, installed: &[Version]| {
            let releases: Vec<_> = releases.into_iter().map(AvailableRelease::from).collect();
            resolve_mature_versions(vulnerable, installed, &releases, minimum_release_age)
        };

        let mut resolution = resolve(supported, installed);

        let fixed_lines: HashSet<_> = resolution
            .resolved
            .iter()
            .chain(resolution.blocked.iter().map(|(version, _)| version))
            .map(release_line)
            .collect();
        let unfixed: Vec<Version> = installed
            .iter()
            .filter(|version| !fixed_lines.contains(&release_line(version)))
            .cloned()
            .collect();

        let fallback = resolve(deprecated, &unfixed);
        resolution.resolved.extend(fallback.resolved);
        resolution.resolved.sort();
        resolution.blocked.extend(fallback.blocked);
        resolution.blocked.sort();
        resolution
    }
}

use crate::core::{
    engine::VersionData,
    http_agent::HttpAgent,
    version_resolver::{
        release_line, resolve_mature_versions, resolve_updates, AvailableRelease, MatureResolution,
    },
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

        Ok(response.resolve_fixes(&parsed_reqs, installed, minimum_release_age))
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

        let mut releases: Vec<_> = response
            .releases()
            .filter(|release| release.version >= current_ver && release.version <= target_ver)
            .map(|release| crate::core::engine::Release {
                version: release.version.to_string(),
                publish_time: release.published_at,
                withdrawn: release.deprecated,
            })
            .collect();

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

        let available_releases =
            response.update_candidates(package, &current_ver, &latest_absolute_ver);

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

    fn registry_response(
        versions: &[(&str, serde_json::Value)],
        unpublished: &[&str],
    ) -> RegistryResponse {
        let published_at = "2026-01-01T00:00:00.000Z";
        let time: HashMap<_, _> = versions
            .iter()
            .map(|(version, _)| *version)
            .chain(unpublished.iter().copied())
            .chain(["created", "modified"])
            .map(|key| (key, published_at))
            .collect();
        let versions: HashMap<_, _> = versions.iter().cloned().collect();
        serde_json::from_value(serde_json::json!({
            "name": "foo",
            "dist-tags": {},
            "time": time,
            "versions": versions,
        }))
        .unwrap()
    }

    fn candidates(response: &RegistryResponse) -> Vec<String> {
        let mut versions: Vec<_> = response
            .update_candidates("foo", &Version::new(1, 0, 0), &Version::new(9, 0, 0))
            .into_iter()
            .map(|release| release.version)
            .collect();
        versions.sort();
        versions.iter().map(Version::to_string).collect()
    }

    fn fixes(response: &RegistryResponse, vulnerable: &str, installed: &str) -> Vec<String> {
        response
            .resolve_fixes(
                &[VersionReq::parse(vulnerable).unwrap()],
                &[Version::parse(installed).unwrap()],
                None,
            )
            .resolved
            .iter()
            .map(Version::to_string)
            .collect()
    }

    #[test]
    fn deprecated_and_unpublished_versions_are_not_update_candidates() {
        let response = registry_response(
            &[
                ("1.0.1", serde_json::json!({})),
                (
                    "1.0.2",
                    serde_json::json!({ "deprecated": "Broken tarball" }),
                ),
                ("1.0.3", serde_json::json!({ "deprecated": true })),
                ("1.0.4", serde_json::json!({ "deprecated": "" })),
                ("1.0.5", serde_json::json!({ "deprecated": false })),
            ],
            &["1.0.6"],
        );
        assert_eq!(candidates(&response), ["1.0.1", "1.0.4", "1.0.5"]);
    }

    #[test]
    fn security_fixes_prefer_versions_that_are_not_deprecated() {
        let response = registry_response(
            &[
                ("1.0.1", serde_json::json!({})),
                (
                    "1.0.2",
                    serde_json::json!({ "deprecated": "Broken tarball" }),
                ),
            ],
            &["1.0.3"],
        );
        assert_eq!(fixes(&response, "<1.0.1", "1.0.0"), ["1.0.1"]);
    }

    #[test]
    fn security_fixes_fall_back_to_deprecated_versions() {
        let response = registry_response(
            &[
                (
                    "1.0.1",
                    serde_json::json!({ "deprecated": "1.x is unsupported" }),
                ),
                ("2.0.0", serde_json::json!({})),
            ],
            &["1.0.2"],
        );
        assert_eq!(fixes(&response, "<1.0.1", "1.0.0"), ["1.0.1"]);
    }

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
