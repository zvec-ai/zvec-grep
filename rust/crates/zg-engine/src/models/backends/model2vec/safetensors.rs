use half::f16;
use safetensors::{Dtype, SafeTensors};

use crate::models::spi::ModelError;

pub(super) struct StaticEmbeddingTable {
    pub(super) values: Vec<f32>,
    pub(super) dimension: usize,
    pub(super) rows: usize,
}

// The pinned Potion models each contain a single dense embedding matrix.
// Leave other layouts (such as quantized or weighted tables) to the upstream loader.
pub(super) fn dense_embedding_table(
    bytes: &[u8],
    tensor_name: &str,
    expected_dimension: usize,
) -> Result<Option<StaticEmbeddingTable>, ModelError> {
    let tensors = SafeTensors::deserialize(bytes).map_err(|error| {
        ModelError::storage_failure("Invalid Model2Vec Safetensors file").with_cause(error)
    })?;
    let Ok(tensor) = tensors.tensor(tensor_name) else {
        return Ok(None);
    };
    if tensors.len() != 1 {
        return Ok(None);
    }
    let &[rows, dimension] = tensor.shape() else {
        return Err(ModelError::storage_failure(
            "Expected a 2-D Model2Vec embedding matrix",
        ));
    };
    if dimension != expected_dimension {
        return Err(ModelError::storage_failure(
            "Unexpected Model2Vec embedding dimension",
        ));
    }
    let values = match tensor.dtype() {
        Dtype::F32 => tensor
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&bytes| f32::from_le_bytes(bytes))
            .collect(),
        Dtype::F16 => tensor
            .data()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&bytes| f16::from_le_bytes(bytes).to_f32())
            .collect(),
        _ => return Ok(None),
    };
    Ok(Some(StaticEmbeddingTable {
        values,
        dimension,
        rows,
    }))
}

#[cfg(test)]
mod tests {
    use half::f16;
    use serde_json::json;

    use super::dense_embedding_table;

    #[test]
    fn parses_typescript_compatible_f32_and_f16_tables() {
        let expected = [1.0_f32, 2.0, 3.0, 4.0];
        for (dtype, data) in [
            (
                "F32",
                expected
                    .into_iter()
                    .flat_map(f32::to_le_bytes)
                    .collect::<Vec<_>>(),
            ),
            (
                "F16",
                expected
                    .into_iter()
                    .flat_map(|value| f16::from_f32(value).to_le_bytes())
                    .collect(),
            ),
        ] {
            let header =
                json!({"embeddings":{"dtype":dtype,"shape":[2,2],"data_offsets":[0,data.len()]}});
            let bytes = fixture(&header, &data);
            let table = dense_embedding_table(&bytes, "embeddings", 2)
                .expect("fixture table should parse")
                .expect("dense table");
            assert_eq!((table.rows, table.dimension), (2, 2));
            assert_eq!(table.values, expected);
        }
    }

    #[test]
    fn leaves_weighted_models_to_the_upstream_loader() {
        let header = json!({
            "embeddings":{"dtype":"F32","shape":[2,2],"data_offsets":[0,16]},
            "weights":{"dtype":"F32","shape":[2],"data_offsets":[16,24]}
        });
        let bytes = fixture(&header, &[0; 24]);
        assert!(
            dense_embedding_table(&bytes, "embeddings", 2)
                .expect("valid model")
                .is_none()
        );
    }

    fn fixture(header: &serde_json::Value, data: &[u8]) -> Vec<u8> {
        let mut header = serde_json::to_vec(header).expect("fixture header");
        header.resize(header.len().next_multiple_of(8), b' ');
        let mut bytes = u64::try_from(header.len())
            .expect("small fixture header")
            .to_le_bytes()
            .to_vec();
        bytes.extend(header);
        bytes.extend_from_slice(data);
        bytes
    }
}
