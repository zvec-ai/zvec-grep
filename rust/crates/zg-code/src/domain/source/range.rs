use crate::{EngineError, EngineResult};

/// Locates an entity in its source or a fragment within its entity's content.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Range {
    Full,
    Byte(ByteRange),
    Text(TextRange),
    Pdf(std::sync::Arc<super::PdfRange>),
}

impl Range {
    /// Half-open offsets in this range's own coordinate space.
    #[must_use]
    pub fn byte_offsets(&self) -> Option<(u64, u64)> {
        match self {
            Self::Full | Self::Pdf(_) => None,
            Self::Byte(range) => Some((range.start_offset(), range.end_offset())),
            Self::Text(range) => Some((
                u64::try_from(range.start_byte_offset()).ok()?,
                u64::try_from(range.end_byte_offset()).ok()?,
            )),
        }
    }

    /// Checks containment between ranges of the same kind.
    ///
    /// # Errors
    /// Returns an invalid-argument error when the ranges are of different kinds.
    pub fn contains(&self, other: &Self) -> EngineResult<bool> {
        match (self, other) {
            (Self::Full, Self::Full) => Ok(true),
            (Self::Byte(outer), Self::Byte(inner)) => Ok(
                outer.start_offset <= inner.start_offset && outer.end_offset >= inner.end_offset
            ),
            (Self::Text(outer), Self::Text(inner)) => Ok(outer.start.byte_offset
                <= inner.start.byte_offset
                && outer.end.byte_offset >= inner.end.byte_offset),
            _ => Err(EngineError::invalid_argument(
                "cannot compare ranges of different kinds",
            )),
        }
    }
}

/// Zero-based, half-open byte offsets in the containing source or content.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
pub struct ByteRange {
    start_offset: u64,
    end_offset: u64,
}

impl ByteRange {
    /// Creates a byte range with ordered offsets.
    ///
    /// # Errors
    /// Returns an invalid-argument error when `start_offset` exceeds `end_offset`.
    #[track_caller]
    pub fn new(start_offset: u64, end_offset: u64) -> EngineResult<Self> {
        if start_offset > end_offset {
            return Err(EngineError::invalid_argument(format!(
                "invalid byte range: offsets {start_offset}..{end_offset} must be ordered",
            )));
        }
        Ok(Self {
            start_offset,
            end_offset,
        })
    }

    #[must_use]
    pub fn start_offset(&self) -> u64 {
        self.start_offset
    }

    #[must_use]
    pub fn end_offset(&self) -> u64 {
        self.end_offset
    }
}

impl<'de> serde::Deserialize<'de> for ByteRange {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Offsets {
            start_offset: u64,
            end_offset: u64,
        }

        let offsets = Offsets::deserialize(deserializer)?;
        Self::new(offsets.start_offset, offsets.end_offset).map_err(serde::de::Error::custom)
    }
}

/// A half-open location in decoded UTF-8 source text, with one-based lines and
/// zero-based byte offsets and columns.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, serde::Serialize)]
pub struct TextRange {
    start: TextPosition,
    end: TextPosition,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, serde::Deserialize, serde::Serialize)]
struct TextPosition {
    byte_offset: usize,
    line: usize,
    byte_column: usize,
}

impl TextRange {
    /// Checks recorded coordinates without reading the source.
    ///
    /// # Errors
    /// Returns an invalid-argument error when the coordinates are inconsistent.
    #[track_caller]
    pub fn from_coordinates(
        start_byte_offset: usize,
        end_byte_offset: usize,
        start_line: usize,
        end_line: usize,
        start_byte_column: usize,
        end_byte_column: usize,
    ) -> EngineResult<Self> {
        let range = Self {
            start: TextPosition {
                byte_offset: start_byte_offset,
                line: start_line,
                byte_column: start_byte_column,
            },
            end: TextPosition {
                byte_offset: end_byte_offset,
                line: end_line,
                byte_column: end_byte_column,
            },
        };
        range.validate()?;
        Ok(range)
    }

    #[must_use]
    pub fn start_byte_offset(&self) -> usize {
        self.start.byte_offset
    }

    #[must_use]
    pub fn end_byte_offset(&self) -> usize {
        self.end.byte_offset
    }

    #[must_use]
    pub fn start_line(&self) -> usize {
        self.start.line
    }

    #[must_use]
    pub fn end_line(&self) -> usize {
        self.end.line
    }

    #[must_use]
    pub fn start_byte_column(&self) -> usize {
        self.start.byte_column
    }

    #[must_use]
    pub fn end_byte_column(&self) -> usize {
        self.end.byte_column
    }

    #[track_caller]
    fn validate(&self) -> EngineResult<()> {
        let valid_position = |position: TextPosition| {
            position.line > 0
                && position.byte_column <= position.byte_offset
                && if position.line == 1 {
                    position.byte_column == position.byte_offset
                } else {
                    position.byte_offset - position.byte_column >= position.line - 1
                }
        };
        let consistent = valid_position(self.start)
            && valid_position(self.end)
            && self.start.byte_offset <= self.end.byte_offset
            && self.start.line <= self.end.line
            && if self.start.line == self.end.line {
                self.start.byte_offset - self.start.byte_column
                    == self.end.byte_offset - self.end.byte_column
            } else {
                (self.end.byte_offset - self.end.byte_column)
                    .checked_sub(self.start.byte_offset)
                    .is_some_and(|distance| distance >= self.end.line - self.start.line)
            };
        if !consistent {
            return Err(EngineError::invalid_argument(format!(
                "invalid text range: {:?}..{:?}; UTF-8 byte offsets, one-based lines, and byte columns must be ordered and consistent",
                self.start, self.end
            )));
        }
        Ok(())
    }
}

/// Decoding rebuilds the range through [`TextRange::from_coordinates`], so a
/// deserialized value carries the same coordinate invariants as a collected
/// one instead of trusting the encoded numbers.
impl<'de> serde::Deserialize<'de> for TextRange {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        /// Mirrors the serialized field names of [`TextRange`].
        #[derive(serde::Deserialize)]
        struct Coordinates {
            start: TextPosition,
            end: TextPosition,
        }

        let Coordinates { start, end } = Coordinates::deserialize(deserializer)?;
        Self::from_coordinates(
            start.byte_offset,
            end.byte_offset,
            start.line,
            end.line,
            start.byte_column,
            end.byte_column,
        )
        .map_err(<D::Error as serde::de::Error>::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserialization_restores_ranges_and_rejects_inconsistent_coordinates() {
        let range = TextRange::from_coordinates(4, 9, 2, 2, 0, 5).expect("valid range");
        let encoded = serde_json::to_value(range).expect("serialize range");
        assert_eq!(
            serde_json::from_value::<TextRange>(encoded).expect("decode range"),
            range
        );

        // The same shape with offsets that disagree with the line numbers.
        let inconsistent = serde_json::json!({
            "start": {"byte_offset": 4, "line": 9, "byte_column": 0},
            "end": {"byte_offset": 9, "line": 12, "byte_column": 5},
        });
        assert!(serde_json::from_value::<TextRange>(inconsistent).is_err());
    }
}
