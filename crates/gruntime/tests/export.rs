use gobby_runtime::{json, pyyaml, yaml};
use serde::Deserialize;
use serde_json::value::RawValue;

const EXPORTS: &str = include_str!("fixtures/yaml_export_vectors.json");
const EDGES: &str = include_str!("fixtures/yaml_resolver_edges.json");

#[derive(Deserialize)]
struct ExportVector<'a> {
    case: &'a str,
    #[serde(borrow)]
    tree: Option<&'a RawValue>,
    float: Option<&'a str>,
    yaml: &'a RawValue,
}

impl ExportVector<'_> {
    fn tree(&self) -> json::Json {
        if let Some(float) = self.float {
            return json::Json::Float(float.parse().expect("non-finite float"));
        }
        self.tree.map_or(json::Json::Null, |tree| {
            json::parse(tree.get().as_bytes()).expect("vector tree")
        })
    }
}

#[derive(Deserialize)]
struct ResolverEdge {
    text: String,
    key_yaml: String,
    value_yaml: String,
}

fn first_export_mismatch(width_cases: bool) -> Option<String> {
    let vectors: Vec<ExportVector<'_>> = serde_json::from_str(EXPORTS).expect("export vectors");
    vectors
        .iter()
        .filter(|vector| vector.case.starts_with("width-") == width_cases)
        .find_map(|vector| {
            let expected: String = serde_json::from_str(vector.yaml.get()).expect("Python YAML");
            let actual = pyyaml::safe_dump(&vector.tree());
            (actual != expected)
                .then(|| format!("{}: actual {actual:?}, expected {expected:?}", vector.case))
        })
}

#[test]
fn emitter_matches_python_vectors() {
    assert_eq!(first_export_mismatch(false), None);
}

#[test]
fn long_strings_fold_at_width_80_like_python() {
    assert_eq!(first_export_mismatch(true), None);
}

#[test]
fn strings_plain_only_when_both_resolvers_read_a_string() {
    let edges: Vec<ResolverEdge> = serde_json::from_str(EDGES).expect("resolver edges");
    for edge in edges {
        let tree = json::Json::Object(vec![("slot".into(), json::Json::Str(edge.text.clone()))]);
        let expected = if yaml::load(&edge.value_yaml).as_ref().ok() == Some(&tree) {
            edge.value_yaml
        } else {
            assert_eq!(edge.value_yaml, format!("slot: {}\n", edge.text));
            format!("slot: '{}'\n", edge.text)
        };
        let actual = pyyaml::safe_dump(&tree);
        assert_eq!(actual, expected, "value {:?}", edge.text);
        assert_eq!(yaml::load(&actual).expect("emitted YAML"), tree);
    }
}

#[test]
fn keys_quoted_by_the_same_rule() {
    let edges: Vec<ResolverEdge> = serde_json::from_str(EDGES).expect("resolver edges");
    for edge in edges {
        let tree = json::Json::Object(vec![(edge.text.clone(), json::Json::Str("marker".into()))]);
        let expected = if yaml::load(&edge.key_yaml).as_ref().ok() == Some(&tree) {
            edge.key_yaml
        } else {
            assert_eq!(edge.key_yaml, format!("{}: marker\n", edge.text));
            format!("'{}': marker\n", edge.text)
        };
        let actual = pyyaml::safe_dump(&tree);
        assert_eq!(actual, expected, "key {:?}", edge.text);
        assert_eq!(yaml::load(&actual).expect("emitted YAML"), tree);
    }
}
