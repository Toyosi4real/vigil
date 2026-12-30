//! What a model call cost, from a price table that can be replaced without touching stored data.

use serde::{Deserialize, Serialize};
use std::path::Path;

/// US dollars for a million tokens.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Price {
    /// Matched against the start of the model name; the longest match wins.
    pub prefix: String,
    pub input: f64,
    pub output: f64,
    /// Price of input tokens read from the prompt cache. A tenth of `input` when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<f64>,
    /// Price of input tokens written to the prompt cache. One and a quarter times `input` when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<f64>,
}

/// The most a million tokens may be priced at, and the most rows a table may have. Both far above anything real.
const HIGHEST: f64 = 100_000.0;
const MOST_ROWS: usize = 500;

#[derive(Clone, Debug, PartialEq)]
pub struct Prices(Vec<Price>);

impl Prices {
    /// The built-in table. A `prices.json` in the data folder replaces it; the Admin page writes that file.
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
        Self(table.iter().map(|(prefix, input, output)| Price { prefix: prefix.to_string(), input: *input, output: *output, cache_read: None, cache_write: None }).collect())
    }

    /// A table someone wrote, checked: every row names a prefix once and carries prices a model could have.
    pub fn from_table(table: Vec<Price>) -> Result<Self, String> {
        if table.len() > MOST_ROWS {
            return Err(format!("a price table holds at most {MOST_ROWS} rows, got {}", table.len()));
        }
        for (index, price) in table.iter().enumerate() {
            let prefix = price.prefix.as_str();
            if prefix.is_empty() || prefix.len() > 120 || prefix != prefix.trim() || prefix.chars().any(char::is_control) {
                return Err(format!("row {}: the model prefix must be 1 to 120 characters with no spaces around it", index + 1));
            }
            if table[..index].iter().any(|earlier| earlier.prefix == prefix) {
                return Err(format!("{prefix} is listed twice"));
            }
            for (name, value) in [("input", Some(price.input)), ("output", Some(price.output)), ("cache_read", price.cache_read), ("cache_write", price.cache_write)] {
                if value.is_some_and(|v| !(0.0..=HIGHEST).contains(&v)) {
                    return Err(format!("{prefix}: the {name} price must be between 0 and {HIGHEST} dollars per million tokens"));
                }
            }
        }
        Ok(Self(table))
    }

    pub fn load(dir: &Path) -> Result<Self, String> {
        let path = dir.join("prices.json");
        if !path.exists() {
            return Ok(Self::builtin());
        }
        let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let table: Vec<Price> = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        Self::from_table(table).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Writes this table as the data folder's `prices.json`, or removes that file when this is the built-in table.
    pub fn save(&self, dir: &Path) -> std::io::Result<()> {
        let path = dir.join("prices.json");
        if *self == Self::builtin() {
            return match std::fs::remove_file(&path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            };
        }
        crate::settings::write_atomically(&path, &serde_json::to_string_pretty(&self.0).map_err(std::io::Error::other)?)
    }

    pub fn table(&self) -> &[Price] {
        &self.0
    }

    /// How a row relates to the built-in table: `built-in` when identical, `changed` when the prefix is built in at
    /// another price, `added` when the built-in table has no such prefix.
    pub fn origin(price: &Price) -> &'static str {
        match Self::builtin().0.iter().find(|b| b.prefix == price.prefix) {
            Some(builtin) if builtin == price => "built-in",
            Some(_) => "changed",
            None => "added",
        }
    }

    fn find(&self, model: &str) -> Option<&Price> {
        self.0.iter().filter(|p| model.starts_with(&p.prefix)).max_by_key(|p| p.prefix.len())
    }

    /// The cost of one call in dollars, or `None` when the model is not in the table.
    pub fn cost(&self, model: &str, input: u64, output: u64, cached: u64, written: u64) -> Option<f64> {
        let price = self.find(model)?;
        let cached = cached.min(input);
        let written = written.min(input - cached);
        let read = price.cache_read.unwrap_or(price.input * 0.1);
        let write = price.cache_write.unwrap_or(price.input * 1.25);
        Some(((input - cached - written) as f64 * price.input + cached as f64 * read + written as f64 * write + output as f64 * price.output) / 1_000_000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_longest_matching_prefix_wins() {
        let prices = Prices::builtin();
        // "claude-fable-5-2" must not be priced as the older "claude-fable-5".
        assert_eq!(prices.cost("claude-fable-5-2", 1_000_000, 0, 0, 0), Some(8.0));
        assert_eq!(prices.cost("claude-fable-5-1", 1_000_000, 0, 0, 0), Some(10.0));
    }

    #[test]
    fn writing_the_prompt_cache_costs_more_than_plain_input_and_no_token_is_charged_twice() {
        let prices = Prices::builtin();
        // Of a million input tokens at $4, 200,000 were read from the cache at a tenth and 300,000 written to it at 1.25 times.
        let cost = prices.cost("claude-opus-5-6", 1_000_000, 0, 200_000, 300_000).unwrap();
        assert!((cost - (0.5 * 4.0 + 0.2 * 0.4 + 0.3 * 5.0)).abs() < 1e-9, "{cost}");
        // Counts that add up to more than the input, from a careless exporter, are held to it.
        assert!((prices.cost("claude-opus-5-6", 100, 0, 80, 500).unwrap() * 1e6 - (80.0 * 0.4 + 20.0 * 5.0)).abs() < 1e-9);
        let own = Prices::from_table(vec![Price { prefix: "m".into(), input: 1.0, output: 1.0, cache_read: None, cache_write: Some(2.0) }]).unwrap();
        assert_eq!(own.cost("m", 1_000_000, 0, 0, 1_000_000), Some(2.0));
    }

    #[test]
    fn input_and_output_are_priced_separately() {
        let cost = Prices::builtin().cost("claude-sonnet-5-6", 2_000, 500, 0, 0).unwrap();
        assert!((cost - (2_000.0 * 2.0 + 500.0 * 10.0) / 1e6).abs() < 1e-12);
    }

    #[test]
    fn cached_input_costs_a_tenth() {
        let prices = Prices::builtin();
        let full = prices.cost("claude-opus-5-6", 1_000_000, 0, 0, 0).unwrap();
        let cached = prices.cost("claude-opus-5-6", 1_000_000, 0, 1_000_000, 0).unwrap();
        assert!((cached - full * 0.1).abs() < 1e-9);
    }

    #[test]
    fn a_prices_file_in_the_data_folder_replaces_the_built_in_table() {
        let dir = std::env::temp_dir().join(format!("vigil-prices-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("prices.json"), r#"[{"prefix": "local-", "input": 1.0, "output": 2.0, "cache_read": 0.5}]"#).unwrap();
        let prices = Prices::load(&dir).unwrap();
        assert_eq!(prices.cost("local-llama", 1_000_000, 1_000_000, 0, 0), Some(3.0));
        assert_eq!(prices.cost("local-llama", 1_000_000, 0, 1_000_000, 0), Some(0.5), "the file's own cache price is used, not a tenth of input");
        assert_eq!(prices.cost("claude-sonnet-5-6", 10, 10, 0, 0), None, "the built-in table is replaced, not added to");

        std::fs::write(dir.join("prices.json"), "{not a table").unwrap();
        let error = Prices::load(&dir).unwrap_err();
        assert!(error.contains("prices.json"), "the error names the file: {error}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_unknown_model_has_no_price_rather_than_a_guess() {
        assert_eq!(Prices::builtin().cost("some-local-model", 10, 10, 0, 0), None);
    }

    #[test]
    fn a_table_with_a_repeated_prefix_or_an_impossible_price_is_refused() {
        let row = |prefix: &str, input: f64, cache_read: Option<f64>| Price { prefix: prefix.into(), input, output: 1.0, cache_read, cache_write: None };
        assert!(Prices::from_table(vec![row("a", 1.0, None), row("b", 0.0, Some(0.5))]).is_ok());
        assert!(Prices::from_table(vec![row("a", 1.0, None), row("a", 2.0, None)]).unwrap_err().contains("listed twice"));
        assert!(Prices::from_table(vec![row("", 1.0, None)]).unwrap_err().contains("row 1"));
        assert!(Prices::from_table(vec![row(" padded", 1.0, None)]).is_err());
        assert!(Prices::from_table(vec![row("a", -1.0, None)]).unwrap_err().contains("input"));
        assert!(Prices::from_table(vec![row("a", f64::NAN, None)]).is_err());
        assert!(Prices::from_table(vec![row("a", 1.0, Some(1e9))]).unwrap_err().contains("cache_read"));
        // The same checks apply to a file someone wrote by hand.
        let dir = std::env::temp_dir().join(format!("vigil-prices-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("prices.json"), r#"[{"prefix": "x", "input": -2, "output": 1}]"#).unwrap();
        assert!(Prices::load(&dir).unwrap_err().contains("prices.json"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_saved_table_is_read_back_and_saving_the_built_in_table_removes_the_file() {
        let dir = std::env::temp_dir().join(format!("vigil-prices-save-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut table = Prices::builtin().table().to_vec();
        table[0].input = 9.5;
        table.push(Price { prefix: "local-".into(), input: 0.2, output: 0.4, cache_read: Some(0.0), cache_write: Some(0.3) });
        let custom = Prices::from_table(table).unwrap();
        custom.save(&dir).unwrap();
        assert_eq!(Prices::load(&dir).unwrap(), custom);
        assert_eq!(custom.table().iter().map(Prices::origin).filter(|o| *o != "built-in").collect::<Vec<_>>(), ["changed", "added"]);
        Prices::builtin().save(&dir).unwrap();
        assert!(!dir.join("prices.json").exists());
        Prices::builtin().save(&dir).unwrap();
        assert_eq!(Prices::load(&dir).unwrap(), Prices::builtin());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
