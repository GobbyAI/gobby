use gobby_templates::prompt_loader::{PromptError, PromptTemplate};
use gobby_templates::sync::rules::sync_embedded_rules;
use gobby_workflows::definitions::RuleDefinitionBody;
use serde_json::{Map, Value, json};

mod support;
#[path = "support/templates.rs"]
mod templates;

use support::{fixture_pool, fixture_runtime, migrated_database};
use templates::{
    LiteralPattern, Mode, RegexFilter, RenderError, Templates, bundled_agent_templates,
    effect_templates, subject,
};

#[test]
fn modes_match_python_undefined_regex_and_whitespace() {
    let renderer = subject();
    let context = json!({"name": "aa", "version": "version 12.3", "word": "two words"});
    let context = context.as_object().unwrap();
    let render = |source| renderer.render(Mode::Rule, source, context);

    assert_eq!(
        render("{{ name | regex_replace('a', 'b') }}"),
        Ok("bb".into())
    );
    for (source, expected) in [
        ("plain text\n", "plain text\n"),
        ("before{{ absent }}after", "beforeafter"),
        (
            "begin\n  {% if name %}\n  hello\n  {% endif %}\nend\n",
            "begin\n  hello\nend",
        ),
        (r"{{ version | regex_search('(\\d+)\\.\\d+') }}", "12"),
        (r"{{ version | regex_search('(\\d+)\\.\\d+', 9) }}", "12.3"),
        ("{{ name | regex_search('(z)') }}", ""),
        (
            r"{{ version | regex_replace('(\\d+)\\.(\\d+)', '\\2/\\1') }}",
            "version 3/12",
        ),
        ("{{ word | shlex_quote }}", "'two words'"),
        (
            "{{ name | filter_that_does_not_exist }}",
            "{{ name | filter_that_does_not_exist }}",
        ),
    ] {
        assert_eq!(render(source).as_deref(), Ok(expected), "{source}");
    }
    assert_eq!(
        renderer.render(Mode::Prompt, "{{ absent }}", context),
        Err(RenderError::Undefined("'absent' is undefined".into()))
    );
}

#[test]
fn sandbox_refuses_mutation_and_unsafe_attributes() {
    let renderer = subject();
    let values = json!({"items": ["original"], "fields": {"key": "value"}});
    let context = values.as_object().unwrap();
    let original = context.clone();
    for mode in [Mode::Rule, Mode::Prompt] {
        assert_eq!(
            renderer.render(mode, "{{ 1 + 1 }}", context),
            Ok("2".into())
        );
        assert_eq!(
            renderer.render(mode, "{{ fields.get('key') }}", context),
            Ok("value".into())
        );
        for (source, attribute, kind) in [
            ("{{ items.append('extra') }}", "append", "list"),
            ("{{ fields.update({'key': 'changed'}) }}", "update", "dict"),
            ("{{ items.__class__() }}", "__class__", "list"),
        ] {
            assert_eq!(
                renderer.render(mode, source, context),
                Err(RenderError::Security(format!(
                    "access to attribute '{attribute}' of '{kind}' object is unsafe."
                ))),
                "{mode:?}: {source}"
            );
            assert_eq!(context, &original, "{mode:?}: {source} changed the input");
        }
    }
}

/// Python's `TemplateEngine(strict_undefined=False)` answers, recorded with the same context: an
/// unsafe attribute is an undefined value whose use raises `SecurityError`, reading it alone is
/// empty text, and every other failure leaves the source (templating.py:308-325).
#[test]
fn rule_mode_refuses_the_use_of_an_unsafe_attribute() {
    let renderer = subject();
    let context = json!({"text": "synthetic", "number": 3});
    let context = context.as_object().unwrap();
    let mut wrong = Vec::new();
    for (source, owner) in [
        ("{{ text.__class__.__mro__ }}", "str"),
        ("{{ text.__class__.name }}", "str"),
        ("{{ text['__class__'].name }}", "str"),
        ("{{ text['__class__']['name'] }}", "str"),
        ("{{ (text|attr('__class__')).name }}", "str"),
        ("{{ text.__class__() }}", "str"),
        ("{{ ''.__class__.__mro__ }}", "str"),
        ("{{ number.__class__.__mro__ }}", "int"),
        ("{{ absent.__class__.name }}", "Undefined"),
        ("{{ text.__class__ + 1 }}", "str"),
        ("{% set kept = text.__class__ %}{{ kept.name }}", "str"),
        ("{{ '{0.__class__.name}'.format(text) }}", "str"),
    ] {
        let rendered = renderer.render(Mode::Rule, source, context);
        let expected = Err(RenderError::Security(format!(
            "access to attribute '__class__' of '{owner}' object is unsafe."
        )));
        if rendered != expected {
            wrong.push((source, rendered));
        }
    }
    assert!(
        wrong.is_empty(),
        "these templates were not refused: {wrong:#?}"
    );
    for (source, expected) in [
        ("{{ text.__class__ }}", ""),
        ("{{ text.__class__ | default('d') }}", "d"),
        ("{{ absent }}", ""),
        ("{{ absent.name }}", "{{ absent.name }}"),
        ("{{ text._private.name }}", "{{ text._private.name }}"),
        ("{{ text + number }}", "{{ text + number }}"),
        ("{{ text | nofilter }}", "{{ text | nofilter }}"),
    ] {
        assert_eq!(
            renderer.render(Mode::Rule, source, context).as_deref(),
            Ok(expected),
            "{source}"
        );
    }
}

/// Python refuses these uses too, although the undefined value satisfies minijinja's operator or
/// the access is hidden behind a binding, an argument, a computed name or a filter's path. The
/// answers are recorded from Python's engine with the same context; only its names for the
/// context's containers differ (`_ReadOnlyList`, `_ReadOnlyDict`).
#[test]
fn rule_mode_allows_an_unsafe_attribute_only_where_python_does() {
    let renderer = subject();
    let context = json!({
        "text": "synthetic",
        "name": "__class__",
        "pattern": "{0.__class__.name}",
        "items": ["a", "b"],
        "fields": {"update": "own", "remove": "own"},
        "names": ["__class__"],
        "rows": [{"remove": "own"}],
        "none": [],
    });
    let context = context.as_object().unwrap();
    for (source, expected) in [
        ("{% if text.__class__ %}y{% else %}n{% endif %}", "n"),
        ("{{ 'y' if text.__class__ else 'n' }}", "n"),
        ("{{ not text.__class__ }}", "True"),
        ("{{ text.__class__ or 'z' }}", "z"),
        ("{{ text.__class__ is defined }}", "False"),
        ("{{ text.__class__ is undefined }}", "True"),
        ("{{ text.__class__ == 1 }}", "False"),
        ("{{ text.__class__ ~ 'a' }}", "a"),
        ("{{ fields['update'] | upper }}", "OWN"),
        ("{{ fields.remove | upper }}", "OWN"),
        ("{{ text | replace('__class__', 'x') }}", "synthetic"),
        ("{{ absent.append | int }}", "{{ absent.append | int }}"),
        ("{% for x in text.__class__ %}y{% endfor %}end", "end"),
        ("{{ text.__class__ | length }}", "0"),
        ("{{ text.__class__ | list }}", "[]"),
        ("{{ text.__class__ | join }}", ""),
        ("{{ text.__class__ | string }}", ""),
        ("{{ text.__class__ | upper }}", ""),
        ("{{ text.__class__ | lower }}", ""),
        ("{{ text.__class__ | trim }}", ""),
        ("{{ text.__class__ | replace('a', 'b') }}", ""),
        ("{{ 1 in text.__class__ }}", "False"),
        ("{% set kept = text.__class__ %}{{ kept }}", ""),
        ("{% set kept = text.__class__ or 1 %}{{ kept | int }}", "1"),
        ("{{ (text.__class__ if 0 else 2) | int }}", "2"),
        ("{{ none | sum(attribute='__class__') }}", "0"),
        (
            "{% for row in rows %}{{ row.remove | upper }}{% endfor %}",
            "OWN",
        ),
        // A difference: Python refuses this name, which is not known before the render. The
        // value is undefined, as for a missing key, so no attribute is read.
        (
            "{% for name in names %}{{ text[name] | int }}{% endfor %}",
            "0",
        ),
    ] {
        assert_eq!(
            renderer.render(Mode::Rule, source, context).as_deref(),
            Ok(expected),
            "{source}"
        );
    }
    let chain = format!("{{{{ (text.__class__{}) | int }}}}", " and 1".repeat(63));
    let mut wrong = Vec::new();
    for (source, attribute, owner) in [
        // 64 operands: each is read once, so the walk ends.
        (chain.as_str(), "__class__", "str"),
        ("{{ text.__class__ | int }}", "__class__", "str"),
        ("{{ text.__class__ < 1 }}", "__class__", "str"),
        (
            "{% set kept = text.__class__ %}{{ kept | int }}",
            "__class__",
            "str",
        ),
        (
            "{% macro show(a) %}{{ a | int }}{% endmacro %}{{ show(text.__class__) }}",
            "__class__",
            "str",
        ),
        (
            "{{ (text.__class__ or text.__class__).name }}",
            "__class__",
            "str",
        ),
        ("{{ text[name] | int }}", "__class__", "str"),
        ("{{ (text | attr(name)).name }}", "__class__", "str"),
        ("{{ pattern.format(text) }}", "__class__", "str"),
        (
            "{{ items | map(attribute='__class__.name') | list }}",
            "__class__",
            "str",
        ),
        (
            "{{ items | selectattr('__class__.name') | list }}",
            "__class__",
            "str",
        ),
        (
            "{{ items | sum(attribute='__class__') }}",
            "__class__",
            "str",
        ),
        ("{{ items.append | int }}", "append", "list"),
        ("{{ items['append'](1) }}", "append", "list"),
        ("{% set f = items.append %}{{ f(1) }}", "append", "list"),
        ("{{ fields.update | int }}", "update", "dict"),
        ("{{ fields['clear'] | int }}", "clear", "dict"),
        (
            "{% set key = name %}{{ text[key] | int }}",
            "__class__",
            "str",
        ),
        (
            "{% macro show(a) %}{{ a.append | int }}{% endmacro %}{{ show(items) }}",
            "append",
            "list",
        ),
    ] {
        let rendered = renderer.render(Mode::Rule, source, context);
        let expected = Err(RenderError::Security(format!(
            "access to attribute '{attribute}' of '{owner}' object is unsafe."
        )));
        if rendered != expected {
            wrong.push((source, rendered));
        }
    }
    assert!(
        wrong.is_empty(),
        "these templates were not refused: {wrong:#?}"
    );
}

#[test]
fn prompt_renderer_delimits_untrusted_and_refuses_without_renderer() {
    let fixture: Value =
        serde_json::from_str(include_str!("../../gtpl/tests/fixtures/prompt_oracle.json")).unwrap();
    let notice = fixture["tree"]["shared/prompts/synth/notice.md"]
        .as_str()
        .unwrap()
        .split_once("\n---\n")
        .unwrap()
        .1;
    let prompt = PromptTemplate {
        name: "synth/notice".into(),
        description: "notice metadata".into(),
        content: notice.into(),
        version: "2.3".into(),
        variables: Some(fixture["variables"].clone()),
        source_path: None,
        scope: "bundled".into(),
    };
    let renderer = subject();
    let render = |body: &str, context: &Map<String, Value>| {
        renderer
            .render(Mode::Prompt, body, context)
            .map_err(|error| error.to_string())
    };
    let empty = Map::new();
    assert_eq!(
        prompt.render(&empty, true, None),
        Err(PromptError::RendererUnavailable)
    );
    for (context, expected) in [
        (&empty, "default_render"),
        (fixture["context"].as_object().unwrap(), "context_render"),
    ] {
        let rendered = prompt.render(context, true, Some(&render)).unwrap();
        assert_eq!(
            rendered.as_bytes(),
            fixture[expected].as_str().unwrap().as_bytes()
        );
    }

    let with_list = json!({"items": []});
    for (name, context) in [
        ("undefined", &empty),
        ("immutable", with_list.as_object().unwrap()),
    ] {
        let path = format!("shared/prompts/synth/{name}.md");
        let invalid = PromptTemplate {
            name: format!("synth/{name}"),
            description: String::new(),
            content: fixture["tree"][path.as_str()].as_str().unwrap().into(),
            version: prompt.version.clone(),
            variables: None,
            source_path: None,
            scope: prompt.scope.clone(),
        };
        assert_eq!(
            invalid.render(context, true, Some(&render)),
            Err(PromptError::Rendering(
                fixture[name].as_str().unwrap().into()
            ))
        );
    }
}

#[test]
fn literal_regex_inventory_uses_jinja_ast() {
    let source = r#"é
{% raw %}{{ value | regex_search('raw') }}{% endraw %}
{# {{ value | regex_search('comment') }} #}
{{ "value | regex_replace('string', 'replacement')" }}
{{ (value | regex_search('\\d+')) | regex_replace(pattern='x\t', replacement='z') }}
{{ value | regex_search(variable_pattern) }}"#;
    let span = |literal: &str| {
        let start = source.find(literal).unwrap();
        start..start + literal.len()
    };
    assert_eq!(
        subject().literal_patterns(source),
        Ok(vec![
            LiteralPattern {
                filter: RegexFilter::Search,
                pattern: r"\d+".into(),
                literal_span: span(r"'\\d+'"),
            },
            LiteralPattern {
                filter: RegexFilter::Replace,
                pattern: "x\t".into(),
                literal_span: span(r"'x\t'"),
            },
        ])
    );
}

#[test]
fn permission_response_inventory_includes_nested_input_updates() {
    let body = RuleDefinitionBody::parse(&json!({
        "event": "permission_request",
        "effects": [{
            "type": "set_permission_response",
            "input_updates": {"paths": ["literal", {"target": "{{ path }}"}]},
            "updated_permissions": [{"scope": "{{ scope }}"}],
        }],
    }))
    .expect("valid synthetic permission response rule");

    assert_eq!(
        effect_templates(&body.effects[0]),
        ["{{ path }}", "{{ scope }}"]
    );
}

#[test]
fn every_bundled_template_compiles() {
    let Some(db) = migrated_database() else {
        return;
    };
    let pool = fixture_pool(db.url());
    let rows = fixture_runtime().block_on(async {
        let report = sync_embedded_rules(&pool).await;
        assert!(report.errors.is_empty(), "{report:?}");
        pool.get()
            .await
            .expect("connect to the isolated registry")
            .query(
                "SELECT name, definition_json::text FROM rule_definitions \
                 WHERE deleted_at IS NULL ORDER BY name",
                &[],
            )
            .await
            .expect("read published rows")
    });
    let renderer = subject();
    let mut failures = Vec::new();
    let mut rule_templates = 0;
    for row in rows {
        let name: &str = row.get(0);
        let body: Value = serde_json::from_str(row.get(1)).expect("persisted rule JSON");
        let body =
            RuleDefinitionBody::parse(&body).unwrap_or_else(|error| panic!("{name}: {error}"));
        for (index, effect) in body.effects.iter().enumerate() {
            for source in effect_templates(effect) {
                rule_templates += 1;
                if let Err(error) = renderer.compile(Mode::Rule, source) {
                    failures.push(format!("rule {name}, effect {index}: {error}"));
                }
            }
        }
    }
    assert!(
        rule_templates > 0,
        "no bundled rule templates were discovered"
    );
    let agent_templates = bundled_agent_templates();
    assert!(
        !agent_templates.is_empty(),
        "no bundled agent prompt templates were discovered"
    );
    for (path, field, source) in agent_templates {
        if let Err(error) = renderer.compile(Mode::Rule, &source) {
            failures.push(format!("{path}, prompts.{field}: {error}"));
        }
    }
    assert!(
        failures.is_empty(),
        "bundled template compilation failed:\n{}",
        failures.join("\n")
    );
}
