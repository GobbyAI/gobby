//! Tree-sitter AST parsing for symbol, import, and call extraction.
//! Ports logic from src/gobby/code_index/parser.py.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::Context as _;
use streaming_iterator::StreamingIterator;
use tree_sitter::{Parser, Query, QueryCursor};

pub(in crate::index::parser) mod calls;
mod inheritance;

use crate::index::MAX_FILE_SIZE;
use crate::index::hasher::{content_hash, symbol_content_hash};
use crate::index::import_resolution::{self, ExtractedImports};
use crate::index::languages;
use crate::index::security;
use crate::index::semantic::SemanticCallResolver;
use crate::models::{ParseResult, Symbol};
use calls::{CallExtractionContext, extract_calls};
use inheritance::extract_inheritance;

pub use crate::index::import_resolution::{
    ImportResolutionContext, build_import_resolution_context,
};

#[cfg(test)]
use calls::{call_qualifier_path, line_terminator_len, split_qualified_callee};

pub(crate) fn parse_file_with_semantic(
    file_path: &Path,
    project_id: &str,
    root_path: &Path,
    exclude_patterns: &[impl AsRef<str>],
    import_context: &ImportResolutionContext,
    semantic_resolver: Option<&mut (dyn SemanticCallResolver + '_)>,
) -> anyhow::Result<Option<ParseResult>> {
    // Security checks
    if !security::validate_path(file_path, root_path) {
        return Ok(None);
    }
    if !security::is_symlink_safe(file_path, root_path) {
        return Ok(None);
    }
    if security::should_exclude_path(root_path, file_path, exclude_patterns) {
        return Ok(None);
    }
    if security::has_secret_extension(file_path) {
        return Ok(None);
    }

    let Ok(meta) = file_path.metadata() else {
        return Ok(None);
    };
    if meta.len() == 0 || meta.len() > MAX_FILE_SIZE {
        return Ok(None);
    }

    if security::is_binary(file_path) {
        return Ok(None);
    }

    let Ok(source) = std::fs::read(file_path) else {
        return Ok(None);
    };
    parse_source_with_semantic(
        file_path,
        project_id,
        root_path,
        source,
        import_context,
        semantic_resolver,
    )
}

/// Parse captured source after the caller has established its eligibility.
/// Ordinary files use the checks above; snapshot indexing supplies verified Git blobs.
pub(crate) fn parse_source_with_semantic(
    file_path: &Path,
    project_id: &str,
    root_path: &Path,
    source: Vec<u8>,
    import_context: &ImportResolutionContext,
    semantic_resolver: Option<&mut (dyn SemanticCallResolver + '_)>,
) -> anyhow::Result<Option<ParseResult>> {
    let file_str = file_path.to_string_lossy();
    let Some(language) = languages::detect_language(&file_str) else {
        return Ok(None);
    };
    let rel_path = file_path
        .canonicalize()
        .ok()
        .and_then(|abs| {
            root_path.canonicalize().ok().and_then(|root| {
                abs.strip_prefix(&root)
                    .ok()
                    .map(crate::index::normalize_storage_path)
            })
        })
        .unwrap_or_else(|| crate::index::normalize_storage_path(Path::new(file_str.as_ref())));

    parse_source_with_identity(
        SourceIdentity {
            rel_path: &rel_path,
            language,
            project_id,
            file_path,
            root_path,
        },
        source,
        import_context,
        semantic_resolver,
    )
}

/// Parses `source` under its checkout-relative name `rel_path`, which is never resolved on disk.
pub(crate) fn parse_source_named(
    rel_path: &str,
    project_id: &str,
    source: Vec<u8>,
) -> anyhow::Result<Option<ParseResult>> {
    let Some(language) = languages::detect_language(rel_path) else {
        return Ok(None);
    };
    parse_source_with_identity(
        SourceIdentity {
            rel_path,
            language,
            project_id,
            file_path: Path::new(rel_path),
            root_path: Path::new(""),
        },
        source,
        &ImportResolutionContext::default(),
        None,
    )
}

struct SourceIdentity<'a> {
    rel_path: &'a str,
    language: &'a str,
    project_id: &'a str,
    file_path: &'a Path,
    root_path: &'a Path,
}

fn parse_source_with_identity(
    identity: SourceIdentity<'_>,
    source: Vec<u8>,
    import_context: &ImportResolutionContext,
    semantic_resolver: Option<&mut (dyn SemanticCallResolver + '_)>,
) -> anyhow::Result<Option<ParseResult>> {
    let mut timings = crate::index::indexer::IndexTimings::new("parse.tree");
    let SourceIdentity {
        rel_path,
        language,
        project_id,
        file_path,
        root_path,
    } = identity;
    let Some(spec) = languages::get_spec(language) else {
        return Ok(None);
    };
    let Some(ts_lang) = languages::get_ts_language_for_path(language, rel_path) else {
        return Ok(None);
    };

    let mut parser = Parser::new();
    if parser.set_language(&ts_lang).is_err() {
        return Ok(None);
    }
    let Some(tree) = parser.parse(&source, None) else {
        return Ok(None);
    };

    let file_content_hash = content_hash(&source);

    let symbol_file = SymbolFileIdentity {
        project_id,
        rel_path,
        content_hash: &file_content_hash,
    };
    // Retrieval ranges include metadata; call scope starts at the original AST definition.
    let mut definition_starts = HashMap::new();
    timings.phase("parse.symbols");
    let mut symbols = extract_symbols(
        &tree,
        &source,
        spec,
        language,
        &ts_lang,
        symbol_file,
        &mut definition_starts,
    )?;
    timings.phase("parse.parents");
    link_parents(&mut symbols);
    collapse_rust_impl_symbols(&mut symbols);
    timings.phase("parse.imports");
    let extracted_imports = extract_imports(
        &tree,
        &source,
        spec,
        language,
        &ts_lang,
        rel_path,
        import_context,
    )?;
    let ctx = CallExtractionContext {
        language,
        ts_lang: &ts_lang,
        rel_path,
        symbols: &symbols,
        definition_starts: &definition_starts,
        import_context,
        import_bindings: &extracted_imports.bindings,
        file_path,
        root_path,
    };
    timings.phase("parse.calls");
    let calls = extract_calls(&tree, &source, spec, ctx, semantic_resolver)?;
    timings.phase("parse.inheritance");
    let inheritance = extract_inheritance(&tree, &source, spec, &ctx, &file_content_hash)?;

    Ok(Some(ParseResult {
        symbols,
        imports: extracted_imports.imports,
        calls,
        inheritance,
        source,
    }))
}

struct SymbolFileIdentity<'a> {
    project_id: &'a str,
    rel_path: &'a str,
    content_hash: &'a str,
}

fn extract_symbols(
    tree: &tree_sitter::Tree,
    source: &[u8],
    spec: &languages::LanguageSpec,
    language: &str,
    ts_lang: &tree_sitter::Language,
    file: SymbolFileIdentity<'_>,
    definition_starts: &mut HashMap<String, usize>,
) -> anyhow::Result<Vec<Symbol>> {
    if spec.symbol_query.trim().is_empty() {
        return Ok(Vec::new());
    }

    let mut timings = crate::index::indexer::IndexTimings::new("symbols.compile_query");
    let query = Query::new(ts_lang, spec.symbol_query).with_context(|| {
        format!(
            "failed to compile symbol query for language `{language}` while parsing {}",
            file.rel_path
        )
    })?;

    timings.phase("symbols.matches");
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(&query, tree.root_node(), source);

    let mut symbols: Vec<Symbol> = Vec::new();
    let mut seen_ids = HashSet::new();
    // Several patterns can capture the same definition node and name (a top-level
    // `const` arrow function is also a top-level variable); the earliest pattern wins.
    let mut definition_slots: HashMap<(usize, usize, String), (usize, usize)> = HashMap::new();
    let capture_names = query.capture_names();
    let name_capture = capture_names.iter().position(|name| *name == "name");
    let definition_kinds = capture_names
        .iter()
        .map(|name| name.strip_prefix("definition."))
        .collect::<Vec<_>>();

    while let Some(m) = matches.next() {
        let mut name_text: Option<String> = None;
        let mut def_node = None;
        let mut kind = String::from("function");

        for cap in m.captures {
            let capture_index = cap.index as usize;
            if name_capture == Some(capture_index) {
                name_text = Some(
                    String::from_utf8_lossy(&source[cap.node.start_byte()..cap.node.end_byte()])
                        .to_string(),
                );
            } else if let Some(Some(k)) = definition_kinds.get(capture_index) {
                def_node = Some(cap.node);
                kind = (*k).to_string();
            }
        }

        let (name, node) = match (name_text, def_node) {
            (Some(n), Some(d)) => (n, d),
            _ => continue,
        };
        let slot_key = (node.start_byte(), node.end_byte(), name.clone());
        let replaced_slot = match definition_slots.get(&slot_key) {
            Some(&(pattern_index, _)) if pattern_index <= m.pattern_index => continue,
            Some(&(_, index)) => Some(index),
            None => None,
        };

        // Signature: first line of definition
        let sig_end = source[node.start_byte()..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|p| node.start_byte() + p)
            .unwrap_or(node.end_byte());
        let mut signature = String::from_utf8_lossy(&source[node.start_byte()..sig_end])
            .trim()
            .to_string();
        if signature.len() > 200 {
            truncate_to_char_boundary(&mut signature, 200);
            signature.push_str("...");
        }

        let docstring = extract_docstring(&node, source, language);
        let declaration_start = declaration_start_node(node, language);
        let byte_start = declaration_start.start_byte();
        let c_hash = symbol_content_hash(source, byte_start, node.end_byte()).unwrap_or_default();
        let (_, line_end) = inclusive_node_lines(&node, source)?;
        let line_start = declaration_start.start_position().row + 1;
        let symbol_id = Symbol::make_id(
            file.project_id,
            file.rel_path,
            file.content_hash,
            &name,
            &kind,
            byte_start,
        );

        if seen_ids.contains(&symbol_id) {
            continue;
        }
        seen_ids.insert(symbol_id.clone());
        definition_starts.insert(symbol_id.clone(), node.start_byte());

        let symbol = Symbol {
            id: symbol_id,
            project_id: file.project_id.to_string(),
            file_path: file.rel_path.to_string(),
            name: name.clone(),
            qualified_name: name,
            kind,
            language: language.to_string(),
            byte_start,
            byte_end: node.end_byte(),
            line_start,
            line_end,
            signature: Some(signature),
            docstring,
            parent_symbol_id: None,
            file_content_hash: file.content_hash.to_string(),
            content_hash: c_hash,
            summary: None,
            created_at: String::new(),
            updated_at: String::new(),
        };
        match replaced_slot {
            Some(index) => {
                seen_ids.remove(&symbols[index].id);
                definition_starts.remove(&symbols[index].id);
                symbols[index] = symbol;
                definition_slots.insert(slot_key, (m.pattern_index, index));
            }
            None => {
                definition_slots.insert(slot_key, (m.pattern_index, symbols.len()));
                symbols.push(symbol);
            }
        }
    }

    Ok(symbols)
}

/// Metadata can live in a declaration wrapper or as preceding siblings.
/// Keep the definition node for signatures, documentation and the end boundary.
fn declaration_start_node<'tree>(
    node: tree_sitter::Node<'tree>,
    language: &str,
) -> tree_sitter::Node<'tree> {
    let mut start = node;
    if let Some(parent) = node.parent()
        && matches!(
            parent.kind(),
            "decorated_definition"
                | "export_statement"
                | "class_member"
                | "declaration"
                | "type_definition"
        )
    {
        let mut cursor = parent.walk();
        if let Some(attribute) = parent.named_children(&mut cursor).find(|child| {
            child.end_byte() <= node.start_byte()
                && matches!(
                    child.kind(),
                    "decorator"
                        | "annotation"
                        | "attribute_declaration"
                        | "attribute_specifier"
                        | "availability_attribute_specifier"
                )
        }) {
            start = attribute;
        }
    }

    let mut previous = node.prev_named_sibling();
    while let Some(sibling) = previous {
        let attribute = match language {
            "rust" => sibling.kind() == "attribute_item",
            "typescript" | "javascript" => sibling.kind() == "decorator",
            "elixir" => {
                sibling.kind() == "unary_operator"
                    && sibling
                        .child_by_field_name("operator")
                        .is_some_and(|op| op.kind() == "@")
            }
            _ => false,
        };
        if attribute {
            start = sibling;
        } else if !matches!(sibling.kind(), "comment" | "line_comment" | "block_comment") {
            break;
        }
        previous = sibling.prev_named_sibling();
    }
    start
}

fn inclusive_node_lines(
    node: &tree_sitter::Node<'_>,
    source: &[u8],
) -> anyhow::Result<(usize, usize)> {
    anyhow::ensure!(
        node.start_byte() < node.end_byte() && node.end_byte() <= source.len(),
        "parser returned invalid definition byte range {}..{} for {} source bytes",
        node.start_byte(),
        node.end_byte(),
        source.len()
    );

    let start = node.start_position().row + 1;
    let end_position = node.end_position();
    let ends_after_line_terminator =
        end_position.column == 0 && source[node.end_byte() - 1] == b'\n';
    let end = end_position.row + usize::from(!ends_after_line_terminator);
    anyhow::ensure!(
        end >= start,
        "parser returned invalid definition line range {start}..{end}"
    );
    Ok((start, end))
}

fn truncate_to_char_boundary(text: &mut String, max_bytes: usize) {
    if text.len() <= max_bytes {
        return;
    }
    let mut boundary = max_bytes;
    while boundary > 0 && !text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    text.truncate(boundary);
}

fn link_parents(symbols: &mut [Symbol]) {
    let mut indices: Vec<usize> = (0..symbols.len()).collect();
    indices.sort_by_key(|&i| symbols[i].byte_start);

    for idx in 0..indices.len() {
        let i = indices[idx];
        for jdx in (0..idx).rev() {
            let j = indices[jdx];
            let parent_kind = symbols[j].kind.as_str();
            if (parent_kind == "class" || parent_kind == "type")
                && symbols[j].byte_start <= symbols[i].byte_start
                && symbols[j].byte_end >= symbols[i].byte_end
            {
                let parent_name = symbols[j].name.clone();
                let parent_id = symbols[j].id.clone();
                let sym = &mut symbols[i];
                sym.parent_symbol_id = Some(parent_id);
                sym.qualified_name = format!("{}.{}", parent_name, sym.name);
                // Elixir module functions are still function symbols, even
                // when nested under a defmodule symbol.
                if sym.kind == "function" && sym.language != "elixir" {
                    sym.kind = "method".to_string();
                }
                break;
            }
        }
    }
}

fn collapse_rust_impl_symbols(symbols: &mut Vec<Symbol>) {
    let canonical_types = symbols
        .iter()
        .filter(|symbol| {
            symbol.language == "rust"
                && (symbol.kind == "class" || symbol.kind == "type")
                && !is_rust_impl_symbol(symbol)
        })
        .map(|symbol| {
            (
                (symbol.file_path.clone(), symbol.name.clone()),
                symbol.id.clone(),
            )
        })
        .collect::<HashMap<_, _>>();

    // impl symbol id -> (implemented type name, canonical type id in the same file).
    // The type name always comes from the impl block, so methods keep their
    // `Type::method` qualified name even when the type is defined in another file
    // (cross-file impl); only the parent link is dropped in that case.
    let impl_parent_map = symbols
        .iter()
        .filter(|symbol| is_rust_impl_symbol(symbol))
        .map(|symbol| {
            (
                symbol.id.clone(),
                (
                    symbol.name.clone(),
                    canonical_types
                        .get(&(symbol.file_path.clone(), symbol.name.clone()))
                        .cloned(),
                ),
            )
        })
        .collect::<HashMap<_, _>>();

    if impl_parent_map.is_empty() {
        return;
    }

    for symbol in symbols.iter_mut() {
        let Some(parent_id) = symbol.parent_symbol_id.as_deref() else {
            continue;
        };
        let Some((type_name, canonical_id)) = impl_parent_map.get(parent_id) else {
            continue;
        };
        symbol.qualified_name = format!("{type_name}::{}", symbol.name);
        symbol.parent_symbol_id = canonical_id.clone();
    }

    symbols.retain(|symbol| !is_rust_impl_symbol(symbol));
}

fn is_rust_impl_symbol(symbol: &Symbol) -> bool {
    symbol.language == "rust"
        && symbol.kind == "class"
        && symbol.signature.as_deref().is_some_and(|signature| {
            signature.starts_with("impl ") || signature.starts_with("unsafe impl ")
        })
}

fn extract_docstring(node: &tree_sitter::Node, source: &[u8], language: &str) -> Option<String> {
    if !matches!(language, "python" | "javascript" | "typescript") {
        return None;
    }

    let mut body = None;
    let mut walk = node.walk();
    for child in node.children(&mut walk) {
        let ty = child.kind();
        if ty == "block" || ty == "statement_block" {
            body = Some(child);
            break;
        }
    }
    let body = body?;

    let mut walk2 = body.walk();
    for child in body.children(&mut walk2) {
        let ty = child.kind();
        if ty == "comment" || ty == "\n" || ty == "newline" {
            continue;
        }

        let string_node = if ty == "string" {
            Some(child)
        } else if ty == "expression_statement" {
            let mut w3 = child.walk();
            child.children(&mut w3).find(|gc| gc.kind() == "string")
        } else {
            None
        };

        let string_node = string_node?;

        // Try string_content child first
        let mut w4 = string_node.walk();
        for sc in string_node.children(&mut w4) {
            if sc.kind() == "string_content" {
                let raw = String::from_utf8_lossy(&source[sc.start_byte()..sc.end_byte()]);
                let trimmed = raw.trim();
                return if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                };
            }
        }

        // Fallback: strip quotes
        let raw =
            String::from_utf8_lossy(&source[string_node.start_byte()..string_node.end_byte()]);
        let raw = raw.trim();
        let stripped = strip_quotes(raw);
        return if stripped.is_empty() {
            None
        } else {
            Some(stripped.to_string())
        };
    }

    None
}

fn strip_quotes(s: &str) -> &str {
    for q in &["\"\"\"", "'''", "\"", "'"] {
        if s.starts_with(q) && s.ends_with(q) && s.len() >= q.len() * 2 {
            return s[q.len()..s.len() - q.len()].trim();
        }
    }
    s
}

fn extract_imports(
    tree: &tree_sitter::Tree,
    source: &[u8],
    spec: &languages::LanguageSpec,
    language: &str,
    ts_lang: &tree_sitter::Language,
    rel_path: &str,
    import_context: &ImportResolutionContext,
) -> anyhow::Result<ExtractedImports> {
    if spec.import_query.trim().is_empty() {
        return Ok(ExtractedImports::default());
    }

    let mut timings = crate::index::indexer::IndexTimings::new("imports.compile_query");
    let query = Query::new(ts_lang, spec.import_query).with_context(|| {
        format!("failed to compile import query for language `{language}` while parsing {rel_path}")
    })?;

    timings.phase("imports.matches");
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(&query, tree.root_node(), source);
    let capture_names = query.capture_names();
    let import_capture = capture_names.iter().position(|name| *name == "import");
    let mut extracted = ExtractedImports::default();

    while let Some(m) = matches.next() {
        for cap in m.captures {
            if import_capture == Some(cap.index as usize) {
                let text =
                    String::from_utf8_lossy(&source[cap.node.start_byte()..cap.node.end_byte()])
                        .trim()
                        .to_string();
                import_resolution::parse_import_statement(
                    language,
                    &text,
                    rel_path,
                    import_context,
                    &mut extracted,
                )?;
            }
        }
    }

    import_resolution::seed_import_bindings(
        language,
        import_context,
        &mut extracted.bindings,
        rel_path,
    );
    Ok(extracted)
}

#[cfg(test)]
mod tests;
