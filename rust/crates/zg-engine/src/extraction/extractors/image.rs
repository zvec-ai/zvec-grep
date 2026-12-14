use crate::domain::{Content, ImageContent, Range};

use crate::extraction::{ExtractedEntity, ExtractedFragment};

pub(in crate::extraction) fn extract(content: ImageContent) -> Vec<ExtractedEntity> {
    vec![ExtractedEntity {
        source_range: Range::Full,
        source_map: None,
        content: Content::Image(content),
        metadata: None,
        fragments: vec![ExtractedFragment::from_range(Range::Full)],
    }]
}

#[cfg(test)]
mod tests {
    use super::extract;
    use crate::domain::{Content, FileFormat, ImageContent, Range};
    use crate::extraction::{ExtractedFragment, test_content, test_metadata};

    #[test]
    fn preserves_image_bytes_format_and_file_range() {
        let content = ImageContent::new(vec![1, 2, 3], FileFormat::Png).expect("image content");
        let entities = extract(content.clone());
        assert_eq!(entities.len(), 1);
        assert_eq!(entities[0].source_range(), &Range::Full);
        assert_eq!(
            entities[0].fragments,
            vec![ExtractedFragment::from_range(Range::Full)]
        );
        assert_eq!(test_metadata(&entities[0]), None);
        assert_eq!(test_content(&entities[0]), Content::Image(content));
    }
}
