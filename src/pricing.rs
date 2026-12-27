//! What a model call cost, from a price table that can be replaced without touching stored data.

use serde::Deserialize;
use std::path::Path;

/// US dollars for a million tokens.
#[derive(Clone, Debug, Deserialize)]
pub struct Price {
    /// Matched against the start of the model name; the longest match wins.
    pub prefix: String,
    pub input: f64,
    pub output: f64,
    /// Price of input tokens read from the prompt cache. A tenth of `input` when left out.
    #[serde(default)]
    pub cache_read: Option<f64>,
}

#[derive(Clone, Debug)]
pub struct Prices(Vec<Price>);

impl Prices {
    /// The built-in table. Put a `prices.json` in the data folder to replace it.
    pub fn builtin() -> Self {
        let table = [
            ("claude-fable-5-2", 8.0, 40.0),
            ("claude-fable-5", 10.0, 50.0),
            ("claude-opus-5-6", 4.0, 20.0),
            ("claude-opus-5-5", 4.0, 20.0),
            ("claude-opus-5", 5.0, 25.0),
            ("claude-opus-4", 5.0, 25.0),
            ("claude-sonnet-5", 2.0, 10.0),
            ("claude-sonnet-4", 3.0, 15.0),
            ("claude-haiku-5", 0.10, 0.50),
            ("claude-haiku-4", 1.0, 5.0),
        ];
        Self(table.iter().map(|(prefix, input, output)| Price { prefix: prefix.to_string(), input: *input, output: *output, cache_read: None }).collect())
    }

    pub fn load(dir: &Path) -> Result<Self, String> {
        let path = dir.join("prices.json");
        if !path.exists() {
            return Ok(Self::builtin());
        }
        let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let table: Vec<Price> = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(Self(table))
    }

    fn find(&self, model: &str) -> Option<&Price> {
        self.0.iter().filter(|p| model.starts_with(&p.prefix)).max_by_key(|p| p.prefix.len())
    }

    /// The cost of one call in dollars, or `None` when the model is not in the table.
    pub fn cost(&self, model: &str, input: u64, output: u64, cached: u64) -> Option<f64> {
        let price = self.find(model)?;
        let cached = cached.min(input);
        let read = price.cache_read.unwrap_or(price.input * 0.1);
        Some(((input - cached) as f64 * price.input + cached as f64 * read + output as f64 * price.output) / 1_000_000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_longest_matching_prefix_wins() {
        let prices = Prices::builtin();
        // "claude-fable-5-2" must not be priced as the older "claude-fable-5".
        assert_eq!(prices.cost("claude-fable-5-2", 1_000_000, 0, 0), Some(8.0));
        assert_eq!(prices.cost("claude-fable-5-1", 1_000_000, 0, 0), Some(10.0));
    }

    #[test]
    fn input_and_output_are_priced_separately() {
        let cost = Prices::builtin().cost("claude-sonnet-5-6", 2_000, 500, 0).unwrap();
        assert!((cost - (2_000.0 * 2.0 + 500.0 * 10.0) / 1e6).abs() < 1e-12);
    }

    #[test]
    fn cached_input_costs_a_tenth() {
        let prices = Prices::builtin();
        let full = prices.cost("claude-opus-5-6", 1_000_000, 0, 0).unwrap();
        let cached = prices.cost("claude-opus-5-6", 1_000_000, 0, 1_000_000).unwrap();
        assert!((cached - full * 0.1).abs() < 1e-9);
    }

    #[test]
    fn a_prices_file_in_the_data_folder_replaces_the_built_in_table() {
        let dir = std::env::temp_dir().join(format!("vigil-prices-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("prices.json"), r#"[{"prefix": "local-", "input": 1.0, "output": 2.0, "cache_read": 0.5}]"#).unwrap();
        let prices = Prices::load(&dir).unwrap();
        assert_eq!(prices.cost("local-llama", 1_000_000, 1_000_000, 0), Some(3.0));
        assert_eq!(prices.cost("local-llama", 1_000_000, 0, 1_000_000), Some(0.5), "the file's own cache price is used, not a tenth of input");
        assert_eq!(prices.cost("claude-sonnet-5-6", 10, 10, 0), None, "the built-in table is replaced, not added to");

        std::fs::write(dir.join("prices.json"), "{not a table").unwrap();
        let error = Prices::load(&dir).unwrap_err();
        assert!(error.contains("prices.json"), "the error names the file: {error}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_unknown_model_has_no_price_rather_than_a_guess() {
        assert_eq!(Prices::builtin().cost("some-local-model", 10, 10, 0), None);
    }
}
