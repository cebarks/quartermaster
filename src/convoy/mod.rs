mod bundles;

/// The bounded declaration parser, not the catalog's tracked-mod filter.
pub(crate) fn declared_bundle_keys(file: &mut std::fs::File) -> anyhow::Result<Vec<String>> {
    bundles::declared_bundle_keys(file)
}
pub(crate) fn portable_publication_path(path: &str) -> bool {
    catalog::portable_path(path)
        && !path.split('/').any(|part| {
            matches!(
                part.split('.')
                    .next()
                    .unwrap_or_default()
                    .to_ascii_uppercase()
                    .as_str(),
                "COM¹" | "COM²" | "COM³" | "LPT¹" | "LPT²" | "LPT³" | "CONIN$" | "CONOUT$"
            )
        })
}

pub mod catalog;
#[allow(dead_code)]
pub mod manifest;
pub mod migrate;
#[allow(dead_code)]
pub mod object_store;
#[allow(dead_code)]
pub mod publisher;
