use super::*;

#[derive(Deserialize)]
struct BackgroundCase {
    name: String,
    source: String,
    records: Vec<BackgroundRecord>,
    answer: Vec<Value>,
    internal_command_outcomes: Option<Vec<Value>>,
}

#[derive(Deserialize)]
struct BackgroundRecord {
    #[serde(flatten)]
    record: Record,
    notice_fields: Option<Map<String, Value>>,
    notice_role: Option<String>,
}

impl BackgroundRecord {
    fn into_record(self) -> TranscriptRecord {
        let mut record = self.record.into_record();
        if let Some(fields) = self.notice_fields {
            let TranscriptRecord::Message(message) = &mut record else {
                panic!("notification fixture must be a message");
            };
            let mut content = "<task-notification>".to_owned();
            for (key, value) in fields {
                let value = expand(value);
                let text = value.as_str().expect("notice field text");
                content.push('<');
                content.push_str(&key);
                content.push('>');
                content.push_str(
                    &text
                        .replace('&', "&amp;")
                        .replace('<', "&lt;")
                        .replace('>', "&gt;"),
                );
                content.push_str("</");
                content.push_str(&key);
                content.push('>');
            }
            content.push_str("</task-notification>");
            message.content = Value::String(content);
            if let Some(role) = self.notice_role {
                message.role = role;
            }
        }
        record
    }
}

#[test]
fn claude_background_validation_evidence_matches_python_and_d33() {
    let fixture = include_str!(
        "../../../../../tests/fixtures/rule_1h_facts/validation_evidence_background.jsonl"
    );
    let config = serde_json::from_value(json!({})).expect("default detection configuration");
    let mut compared = 0;
    for row in fixture.lines() {
        let BackgroundCase {
            name,
            source,
            records,
            mut answer,
            internal_command_outcomes,
        } = serde_json::from_str(row).expect("valid background fixture");
        let events = records
            .into_iter()
            .enumerate()
            .map(|(index, record)| ParseEvent {
                raw_line_no: index,
                parsed_index: index,
                records: vec![record.into_record()],
                parser_safe: true,
                ..ParseEvent::default()
            });
        let source = match source.as_str() {
            "claude" => CliFormat::Claude,
            "codex" => CliFormat::Codex,
            _ => panic!("{name}: unexpected fixture source {source}"),
        };
        let runs = assemble_validation_runs(source, None, &config, events);
        if let Some(wanted) = internal_command_outcomes {
            let actual: Vec<_> = runs
                .iter()
                .filter(|row| row.run.categories.is_empty())
                .map(|row| {
                    json!([
                        row.run.command,
                        outcome_label(row.run.outcome),
                        row.exit_code
                    ])
                })
                .collect();
            assert_eq!(actual, wanted, "{name}: internal command outcomes");
        }
        let validation = runs
            .into_iter()
            .filter_map(AssembledRun::into_validation_run)
            .collect();
        for run in &mut answer {
            run["started_at"] = instant(arm_time(&run["started_at"]).expect("oracle start time"));
        }
        assert_eq!(project(validation), answer, "{name}");
        compared += 1;
    }
    assert_eq!(compared, 64);
}
