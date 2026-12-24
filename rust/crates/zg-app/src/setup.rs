use std::path::Path;
use zg_engine::{
    EngineError,
    api::context::{ContextOptions, options::CollectionKind},
};

/// First-time image searches need a model that accepts images for their target kinds.
#[must_use]
pub fn missing_image_index_error(request: &ContextOptions, root: &Path) -> Option<EngineError> {
    if request.query_image.is_none() && !request.target_kinds.contains(&CollectionKind::Image) {
        return None;
    }
    let model = match request.target_kinds.as_slice() {
        [CollectionKind::Text] => {
            "local/potion-code-16m-v2 --embedding text=local/embeddinggemma-2"
        }
        [CollectionKind::Image] => {
            "local/potion-code-16m-v2 --embedding image=local/embeddinggemma-2"
        }
        _ => "local/embeddinggemma-2",
    };
    Some(EngineError::not_found(format!(
        "No index found in {}. To enable image search, first index this workspace with an image-capable model, e.g. `zg --index --embedding {model}`.",
        crate::output_path(root).display()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_image_index_guidance_preserves_the_requested_collections() {
        use zg_engine::api::context::options::QueryImage;
        let root = std::env::temp_dir();
        let mut request = ContextOptions::default();
        assert!(missing_image_index_error(&request, &root).is_none());
        request.query_image = Some(QueryImage::Path {
            path: root.join("photo.jpg"),
        });
        let command = |request: &ContextOptions| {
            missing_image_index_error(request, &root)
                .expect("image model guidance")
                .to_string()
        };
        assert!(command(&request).contains("--embedding local/embeddinggemma-2"));
        request.target_kinds = vec![CollectionKind::Text];
        assert!(command(&request).contains(
            "--embedding local/potion-code-16m-v2 --embedding text=local/embeddinggemma-2"
        ));
        request.target_kinds.push(CollectionKind::Image);
        assert!(command(&request).contains("--embedding local/embeddinggemma-2"));
        request.query_image = None;
        request.target_kinds = vec![CollectionKind::Image];
        assert!(command(&request).contains(
            "--embedding local/potion-code-16m-v2 --embedding image=local/embeddinggemma-2"
        ));
    }
}
