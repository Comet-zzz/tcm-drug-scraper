//! Data-processing layer: cleaning + de-duplication + CSV export.

use std::collections::HashSet;
use std::path::Path;

use anyhow::{Context, Result};

use crate::config::{EXTRA_COLUMNS, FIELDS, FIELD_COLUMNS};
use crate::parse::Record;
use crate::utils::clean_text;

/// Turn the parsed records into a cleaned, de-duplicated, sorted dataset.
pub fn build_dataset(records: Vec<Record>) -> Vec<Record> {
    let total = records.len();

    // 1) Second-pass cleaning per field (a selector hit may still contain newlines, full-width spaces, etc.)
    let mut cleaned: Vec<Record> = records
        .into_iter()
        .map(|mut record| {
            for field in FIELDS {
                let value = record.get(field).and_then(clean_text);
                record.set(field, value);
            }
            record
        })
        .collect();

    // 2) Missing-value stats (to tell a failed selector from a genuinely empty page)
    let missing: Vec<String> = FIELDS
        .iter()
        .map(|field| {
            let count = cleaned
                .iter()
                .filter(|record| record.get(field).is_none())
                .count();
            format!("{field}: {count}")
        })
        .collect();
    tracing::info!("Missing-value stats: {{{}}}", missing.join(", "));

    // 3) Drop rows with no drug name (the name is the primary key for downstream LLM extraction)
    let before = cleaned.len();
    cleaned.retain(|record| record.drug_name.is_some());
    let dropped = before - cleaned.len();
    if dropped > 0 {
        tracing::warn!("Dropped {} record(s) without a drug name", dropped);
    }

    // 4) De-duplication: first by the business key "drug_name + ingredients", then by
    //    "drug_name + source_url".
    let before = cleaned.len();
    let mut seen_business: HashSet<(String, String)> = HashSet::new();
    cleaned.retain(|record| {
        let name = record.drug_name.clone().unwrap_or_default();
        let ingredients = record.ingredients.clone().unwrap_or_default();
        seen_business.insert((name, ingredients))
    });

    let mut seen_source: HashSet<(String, String)> = HashSet::new();
    cleaned.retain(|record| {
        let name = record.drug_name.clone().unwrap_or_default();
        seen_source.insert((name, record.source_url.clone()))
    });
    tracing::info!("De-duplication: {} -> {} rows", before, cleaned.len());

    // 5) Stable sort by drug name.
    cleaned.sort_by(|a, b| {
        a.drug_name
            .as_deref()
            .unwrap_or("")
            .cmp(b.drug_name.as_deref().unwrap_or(""))
    });

    tracing::debug!(
        "Prepared {} record(s) from {} parsed page(s)",
        cleaned.len(),
        total
    );
    cleaned
}

/// Export the CSV.
///
/// Key point: the file starts with a UTF-8 BOM (`utf-8-sig`) so Excel opens the Chinese text
/// without mojibake. Missing values are filled with `N/A` so downstream LLM extraction can tell
/// "the page did not state it" from "parsing failed".
pub fn export_csv(records: &[Record], out_path: &Path) -> Result<usize> {
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
    }

    let mut buffer: Vec<u8> = Vec::new();
    buffer.extend_from_slice(&[0xEF, 0xBB, 0xBF]);

    {
        let mut writer = csv::Writer::from_writer(&mut buffer);
        let mut headers: Vec<&str> = FIELD_COLUMNS.iter().map(|(_, column)| *column).collect();
        headers.extend_from_slice(EXTRA_COLUMNS);
        writer.write_record(&headers)?;

        for record in records {
            let mut row: Vec<&str> = Vec::with_capacity(headers.len());
            for field in FIELDS {
                row.push(record.get(field).unwrap_or("N/A"));
            }
            row.push(&record.source_url);
            row.push(&record.scraped_at);
            writer.write_record(&row)?;
        }
        writer.flush()?;
    }

    std::fs::write(out_path, &buffer)
        .with_context(|| format!("cannot write {}", out_path.display()))?;
    tracing::info!(
        "Exported {} record(s) -> {} (UTF-8-SIG)",
        records.len(),
        out_path.display()
    );
    Ok(records.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(name: &str, ingredients: &str, url: &str) -> Record {
        Record {
            drug_name: Some(name.to_string()),
            ingredients: Some(ingredients.to_string()),
            source_url: url.to_string(),
            scraped_at: "2026-01-01 00:00:00".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn dedupes_and_drops_anonymous_records() {
        let records = vec![
            record("黄芩片", "黄芩", "https://a/1"),
            record("黄芩片", "黄芩", "https://a/2"),
            record("黄连上清片", "黄连", "https://a/3"),
            Record::default(),
        ];
        let dataset = build_dataset(records);
        assert_eq!(dataset.len(), 2);
        assert_eq!(dataset[0].drug_name.as_deref(), Some("黄芩片"));
    }
}
