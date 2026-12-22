//! Vector similarity, BM25 keyword scoring and embedding blob encoding.

/// Scale `vector` to unit length in place (no-op for the zero vector).
pub(crate) fn normalize(vector: &mut [f32]) {
    let norm = vector.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > f32::EPSILON {
        for value in vector.iter_mut() {
            *value /= norm;
        }
    }
}

/// Dot product; cosine similarity for unit vectors.
pub(crate) fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// Lowercase ASCII words plus CJK characters and character bigrams.
pub(crate) fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut word = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            word.push(ch.to_ascii_lowercase());
        } else {
            if !word.is_empty() {
                tokens.push(std::mem::take(&mut word));
            }
            if is_cjk(ch) {
                tokens.push(ch.to_string());
            }
        }
    }
    if !word.is_empty() {
        tokens.push(word);
    }
    let chars: Vec<char> = text.chars().collect();
    for pair in chars.windows(2) {
        if is_cjk(pair[0]) && is_cjk(pair[1]) {
            tokens.push(format!("{}{}", pair[0], pair[1]));
        }
    }
    tokens
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
    )
}

/// Okapi BM25 of each document against the query terms.
pub(crate) fn bm25(query: &[String], documents: &[&str]) -> Vec<f32> {
    const K1: f32 = 1.2;
    const B: f32 = 0.75;
    let tokenized: Vec<Vec<String>> = documents.iter().map(|doc| tokenize(doc)).collect();
    let count = tokenized.len() as f32;
    if count == 0.0 {
        return Vec::new();
    }
    let average_len = tokenized.iter().map(Vec::len).sum::<usize>() as f32 / count;
    let mut scores = vec![0.0f32; tokenized.len()];
    for term in query {
        let document_frequency = tokenized.iter().filter(|doc| doc.contains(term)).count() as f32;
        if document_frequency == 0.0 {
            continue;
        }
        let idf = ((count - document_frequency + 0.5) / (document_frequency + 0.5) + 1.0).ln();
        for (index, doc) in tokenized.iter().enumerate() {
            let frequency = doc.iter().filter(|token| *token == term).count() as f32;
            if frequency == 0.0 {
                continue;
            }
            let length = doc.len() as f32;
            scores[index] += idf * frequency * (K1 + 1.0)
                / (frequency + K1 * (1.0 - B + B * length / average_len.max(1.0)));
        }
    }
    scores
}

pub(crate) fn min_max(values: &[f32]) -> (f32, f32) {
    values
        .iter()
        .copied()
        .fold((f32::MAX, f32::MIN), |(min, max), value| {
            (min.min(value), max.max(value))
        })
}

/// Min-max to [0, 1]; a flat list scores 0 everywhere.
pub(crate) fn scale01(value: f32, min: f32, max: f32) -> f32 {
    if max - min <= f32::EPSILON {
        0.0
    } else {
        (value - min) / (max - min)
    }
}

pub(crate) fn vector_to_blob(vector: &[f32]) -> Vec<u8> {
    vector
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

pub(crate) fn blob_to_vector(blob: &[u8]) -> Vec<f32> {
    blob.chunks_exact(4)
        .map(|bytes| f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::blob_to_vector;
    use super::vector_to_blob;
    use super::*;

    #[test]
    fn vectors_roundtrip_and_normalize() {
        let mut vector = vec![3.0, 4.0];
        normalize(&mut vector);
        assert!((vector[0] - 0.6).abs() < 1e-6);
        assert!((vector[1] - 0.8).abs() < 1e-6);
        let blob = vector_to_blob(&vector);
        assert_eq!(blob_to_vector(&blob), vector);
    }
}
