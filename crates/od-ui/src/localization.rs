//! Fluent resources and the documented language fallback chains.

use fluent_bundle::{FluentArgs, FluentBundle, FluentResource};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    ZhCn,
    EnUs,
    ZhTw,
    JaJp,
}

impl Language {
    pub fn from_tag(tag: &str) -> Self {
        let tag = tag.replace('_', "-").to_ascii_lowercase();
        if tag.starts_with("zh") {
            if tag.contains("hant")
                || tag.starts_with("zh-tw")
                || tag.starts_with("zh-hk")
                || tag.starts_with("zh-mo")
            {
                Self::ZhTw
            } else {
                Self::ZhCn
            }
        } else if tag.starts_with("ja") {
            Self::JaJp
        } else {
            Self::EnUs
        }
    }

    pub fn tag(self) -> &'static str {
        match self {
            Self::ZhCn => "zh-CN",
            Self::EnUs => "en-US",
            Self::ZhTw => "zh-TW",
            Self::JaJp => "ja-JP",
        }
    }

    fn source(self) -> &'static str {
        match self {
            Self::ZhCn => include_str!("../locales/zh-CN.ftl"),
            Self::EnUs => include_str!("../locales/en-US.ftl"),
            Self::ZhTw => include_str!("../locales/zh-TW.ftl"),
            Self::JaJp => include_str!("../locales/ja-JP.ftl"),
        }
    }

    fn chain(self) -> &'static [Self] {
        match self {
            Self::ZhCn => &[Self::ZhCn, Self::EnUs],
            Self::EnUs => &[Self::EnUs],
            Self::ZhTw => &[Self::ZhTw, Self::ZhCn, Self::EnUs],
            Self::JaJp => &[Self::JaJp, Self::EnUs],
        }
    }
}

pub(crate) struct Localizer {
    bundles: Vec<FluentBundle<FluentResource>>,
}

impl Localizer {
    pub(crate) fn new(language: Language) -> Self {
        Self {
            bundles: language
                .chain()
                .iter()
                .map(|language| bundle(*language, language.source()))
                .collect(),
        }
    }

    pub(crate) fn text(&self, key: &str) -> String {
        self.format(key, None)
    }

    pub(crate) fn format(&self, key: &str, args: Option<&FluentArgs<'_>>) -> String {
        for bundle in &self.bundles {
            if let Some(pattern) = bundle.get_message(key).and_then(|message| message.value()) {
                let mut errors = Vec::new();
                let text = bundle.format_pattern(pattern, args, &mut errors);
                if errors.is_empty() {
                    return text.into_owned();
                }
            }
        }
        key.to_owned()
    }

    pub(crate) fn bytes(&self, bytes: u64) -> String {
        let keys = [
            "bytes-b",
            "bytes-kib",
            "bytes-mib",
            "bytes-gib",
            "bytes-tib",
        ];
        let mut value = bytes as f64;
        let mut unit = 0;
        while value >= 1024.0 && unit < keys.len() - 1 {
            value /= 1024.0;
            unit += 1;
        }
        let mut args = FluentArgs::new();
        args.set(
            "value",
            if unit == 0 {
                bytes.to_string()
            } else {
                format!("{value:.1}")
            },
        );
        self.format(keys[unit], Some(&args))
    }
}

fn bundle(language: Language, source: &str) -> FluentBundle<FluentResource> {
    let resource =
        FluentResource::try_new(source.to_owned()).expect("valid bundled Fluent resource");
    let mut bundle = FluentBundle::new(vec![language.tag().parse().expect("valid bundled locale")]);
    bundle.set_use_isolating(false);
    bundle
        .add_resource(resource)
        .expect("unique message identifiers");
    bundle
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_bundled_languages_parse_and_have_the_same_messages() {
        let english = Language::EnUs.source();
        for language in [
            Language::ZhCn,
            Language::EnUs,
            Language::ZhTw,
            Language::JaJp,
        ] {
            let bundle = bundle(language, language.source());
            for line in english
                .lines()
                .filter(|line| !line.starts_with(' ') && line.contains(" = "))
            {
                let key = line.split_once(" = ").unwrap().0;
                assert!(
                    bundle.get_message(key).is_some(),
                    "{} missing {key}",
                    language.tag()
                );
            }
            let strings = Localizer::new(language);
            assert_eq!(strings.bytes(1536), "1.5 KiB");
            assert_ne!(strings.text("app-title"), "app-title");
        }
    }

    #[test]
    fn language_aliases_and_fallbacks_follow_the_specification() {
        assert_eq!(Language::from_tag("zh_HK"), Language::ZhTw);
        assert_eq!(Language::from_tag("zh-Hans-CN"), Language::ZhCn);
        assert_eq!(Language::from_tag("ja"), Language::JaJp);
        assert_eq!(Language::from_tag("de-DE"), Language::EnUs);
        let strings = Localizer {
            bundles: vec![
                bundle(Language::ZhTw, "own = Traditional"),
                bundle(Language::ZhCn, "middle = Simplified"),
                bundle(Language::EnUs, "last = English"),
            ],
        };
        assert_eq!(strings.text("middle"), "Simplified");
        assert_eq!(strings.text("last"), "English");
    }
}
