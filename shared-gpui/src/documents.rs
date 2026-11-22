//! File-manager arguments and macOS document-open URLs. Resolve arguments in the sending
//! process: a running instance may have a different working directory.
use std::path::PathBuf;

pub fn arguments() -> Vec<PathBuf> {
    std::env::args_os()
        .skip(1)
        .map(PathBuf::from)
        .filter(|path| supported(path))
        .filter_map(|path| std::path::absolute(path).ok())
        .collect()
}

pub fn urls(urls: Vec<String>) -> Vec<PathBuf> {
    urls.into_iter()
        .filter_map(|value| url::Url::parse(&value).ok()?.to_file_path().ok())
        .filter(|path| supported(path))
        .collect()
}

fn supported(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("lwpack") || ext.eq_ignore_ascii_case("lwmode"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn document_urls_decode_paths_and_reject_other_schemes() {
        let first = std::env::temp_dir().join("Pack # ü one.lwpack");
        let second = std::env::temp_dir().join("Mode.LWMODE");
        let paths = super::urls(vec![
            url::Url::from_file_path(&first).unwrap().to_string(),
            "https://example.com/a.lwpack".into(),
            url::Url::from_file_path(&second).unwrap().to_string(),
            url::Url::from_file_path(std::env::temp_dir().join("image.png"))
                .unwrap()
                .to_string(),
        ]);
        assert_eq!(paths, vec![first, second]);
    }
}
