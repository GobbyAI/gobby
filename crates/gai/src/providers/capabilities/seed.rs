//! Cold-start catalog rows. Versioned models are discovered by the collectors.

use super::collectors::{CapabilityModel, SourceSpec};

pub(super) struct Seed {
    pub provider: &'static str,
    pub models: Vec<CapabilityModel>,
    pub sources: Vec<SourceSpec>,
}

fn source(key: &str, url: Option<&str>) -> SourceSpec {
    SourceSpec {
        key: key.into(),
        url: url.map(str::to_owned),
        required: true,
    }
}

pub(super) fn seeds() -> [Seed; 3] {
    let models = [
        ("fable", "Claude Fable", &[][..]),
        ("opus", "Claude Opus", &["opus[1m]", "opusplan"][..]),
        ("sonnet", "Claude Sonnet", &["sonnet[1m]"][..]),
        ("haiku", "Claude Haiku", &[][..]),
    ]
    .into_iter()
    .map(|(id, display, aliases)| {
        let mut model = CapabilityModel::new(id.into(), display.into());
        model.aliases = aliases.iter().map(|alias| (*alias).into()).collect();
        model.efforts = Some(
            ["low", "medium", "high", "xhigh", "max"]
                .map(str::to_owned)
                .to_vec(),
        );
        model
    })
    .collect();
    [
        Seed {
            provider: "agy",
            models: vec![],
            sources: vec![source("bundled", None)],
        },
        Seed {
            provider: "claude",
            models,
            sources: vec![
                source(
                    "models-overview",
                    Some("https://platform.claude.com/docs/en/about-claude/models/overview.md"),
                ),
                source(
                    "model-config",
                    Some("https://code.claude.com/docs/en/model-config.md"),
                ),
                source(
                    "effort-docs",
                    Some("https://platform.claude.com/docs/en/build-with-claude/effort.md"),
                ),
            ],
        },
        Seed {
            provider: "droid",
            models: vec![],
            sources: vec![source(
                "factory-models",
                Some("https://docs.factory.ai/models.md"),
            )],
        },
    ]
}
