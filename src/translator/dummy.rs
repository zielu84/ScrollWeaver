use anyhow::Result;

use super::Translator;

pub struct DummyTranslator {
    prefix: String,
}

impl DummyTranslator {
    pub fn new(prefix: String) -> Self {
        Self { prefix }
    }
}

impl Translator for DummyTranslator {
    fn translate_batch(&self, texts: &[String], target_lang: &str) -> Result<Vec<String>> {
        let marker = self.prefix.replace("{lang}", target_lang);
        Ok(texts
            .iter()
            .map(|text| format!("{marker} {text}"))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes_each_line_with_language_marker() {
        let translator = DummyTranslator::new("[{lang}]".to_string());
        let out = translator
            .translate_batch(&["hello".to_string()], "pl")
            .expect("translate");
        assert_eq!(out, vec!["[pl] hello"]);
    }
}
