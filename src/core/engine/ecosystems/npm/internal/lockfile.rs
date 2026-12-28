use std::collections::HashMap;

use anyhow::{Context, Result};

/// The document of a `pnpm-lock.yaml` that describes the project, or `Null` if the file is empty.
///
/// Since pnpm 11 the lockfile can hold several YAML documents: one for pnpm's own environment
/// (`packageManagerDependencies`), then the project's lockfile.
pub(crate) fn project_document(lock_content: &str) -> Result<noyalib::Value> {
    let documents = noyalib::load_all(lock_content)
        .and_then(|docs| docs.collect::<std::result::Result<Vec<_>, _>>())
        .context("Failed to parse pnpm-lock.yaml")?;
    Ok(documents
        .into_iter()
        .next_back()
        .unwrap_or(noyalib::Value::Null))
}

/// The locked version of every direct dependency, by importer path and package name.
pub(crate) fn importer_versions(
    lock_content: &str,
) -> Result<HashMap<String, HashMap<String, String>>> {
    let document = project_document(lock_content)?;
    let mut versions = HashMap::new();
    let Some(importers) = document.get("importers").and_then(|i| i.as_mapping()) else {
        return Ok(versions);
    };
    for (path, importer) in importers {
        let mut locked = HashMap::new();
        for dep_type in ["dependencies", "devDependencies", "optionalDependencies"] {
            let Some(deps) = importer.get(dep_type).and_then(|d| d.as_mapping()) else {
                continue;
            };
            for (name, info) in deps {
                if let Some(version) = info.get("version").and_then(|v| v.as_str()) {
                    let version = version.split('(').next().unwrap_or("");
                    locked.insert(name.to_string(), version.to_string());
                }
            }
        }
        versions.insert(path.to_string(), locked);
    }
    Ok(versions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::engine::ecosystems::npm::extract_versions_from_lock;

    const MULTI_DOCUMENT: &str = "---
lockfileVersion: '9.0'

importers:

  .:
    configDependencies: {}
    packageManagerDependencies:
      pnpm:
        specifier: 12.9.0
        version: 12.9.0

packages:

  pnpm@12.9.0:
    resolution: {integrity: sha512-AAAA}

---
lockfileVersion: '9.0'

importers:

  .:
    dependencies:
      react-dom:
        specifier: ^19.0.0
        version: 19.3.0(react@19.3.0)

packages:

  react-dom@19.3.0:
    resolution: {integrity: sha512-BBBB}

  react@19.3.0:
    resolution: {integrity: sha512-CCCC}
";

    #[test]
    fn reads_direct_dependencies_from_multi_document_lockfile() {
        let versions = importer_versions(MULTI_DOCUMENT).unwrap();

        assert_eq!(versions["."]["react-dom"], "19.3.0");
        assert_eq!(versions["."].len(), 1);
    }

    #[test]
    fn reads_project_packages_from_multi_document_lockfile() {
        let versions = extract_versions_from_lock(MULTI_DOCUMENT).unwrap();

        assert_eq!(versions.len(), 2);
        assert!(versions["react-dom"].contains("19.3.0"));
        assert!(versions["react"].contains("19.3.0"));
    }

    #[test]
    fn reports_malformed_lockfile() {
        let malformed = "packages: [unclosed";

        assert!(importer_versions(malformed).is_err());
        assert!(extract_versions_from_lock(malformed).is_err());
    }

    #[test]
    fn empty_lockfile_has_no_versions() {
        assert!(importer_versions("").unwrap().is_empty());
        assert!(extract_versions_from_lock("").unwrap().is_empty());
    }
}
