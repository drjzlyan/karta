//! Turns MCP tool schemas into a TypeScript API the model can read.

use serde_json::{Map, Value};

/// One MCP tool, reduced to what the generator and the guard need.
#[derive(Debug, Clone)]
pub struct ToolInfo {
    pub name: String,
    pub description: String,
    pub input: Map<String, Value>,
    pub output: Option<Map<String, Value>>,
    pub read_only: bool,
}

/// Make a valid JS identifier out of a server or tool name.
pub fn ident(s: &str) -> String {
    let mut out: String =
        s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '$' { c } else { '_' }).collect();
    if out.chars().next().is_none_or(|c| c.is_ascii_digit()) {
        out.insert(0, '_');
    }
    const RESERVED: &[&str] = &[
        "await",
        "break",
        "case",
        "catch",
        "class",
        "const",
        "continue",
        "debugger",
        "default",
        "delete",
        "do",
        "else",
        "enum",
        "export",
        "extends",
        "false",
        "finally",
        "for",
        "function",
        "if",
        "import",
        "in",
        "instanceof",
        "new",
        "null",
        "return",
        "super",
        "switch",
        "this",
        "throw",
        "true",
        "try",
        "typeof",
        "var",
        "void",
        "while",
        "with",
        "yield",
        "let",
        "static",
    ];
    if RESERVED.contains(&out.as_str()) {
        out.push('_');
    }
    out
}

fn comment(s: &str, max: usize) -> String {
    let one: String = s.split_whitespace().collect::<Vec<_>>().join(" ").replace("*/", "* /");
    if one.chars().count() > max { one.chars().take(max).collect::<String>() + "…" } else { one }
}

fn quote_key(k: &str) -> String {
    if ident(k) == k { k.to_string() } else { Value::from(k).to_string() }
}

/// JSON Schema → TypeScript type.
pub fn ts_type(schema: &Value, root: &Map<String, Value>, depth: usize) -> String {
    let Some(s) = schema.as_object() else { return "any".into() };
    if depth > 6 {
        return "any".into();
    }
    if let Some(r) = s.get("$ref").and_then(Value::as_str) {
        let target = r.strip_prefix("#/").and_then(|p| {
            p.split('/').try_fold(None::<&Value>, |cur, k| {
                Some(Some(cur.map_or_else(|| root.get(k), |v| v.get(k))?))
            })?
        });
        return target.map_or("any".into(), |t| ts_type(t, root, depth + 1));
    }
    if let Some(values) = s.get("enum").and_then(Value::as_array) {
        return values.iter().map(Value::to_string).collect::<Vec<_>>().join(" | ");
    }
    if let Some(c) = s.get("const") {
        return c.to_string();
    }
    for k in ["anyOf", "oneOf"] {
        if let Some(v) = s.get(k).and_then(Value::as_array) {
            return union(v.iter().map(|x| ts_type(x, root, depth + 1)));
        }
    }
    match s.get("type") {
        Some(Value::Array(types)) => union(types.iter().map(|t| {
            let mut one = s.clone();
            one.insert("type".into(), t.clone());
            ts_type(&Value::Object(one), root, depth + 1)
        })),
        Some(Value::String(t)) => match t.as_str() {
            "string" => "string".into(),
            "number" | "integer" => "number".into(),
            "boolean" => "boolean".into(),
            "null" => "null".into(),
            "array" => {
                format!("Array<{}>", s.get("items").map_or("any".into(), |i| ts_type(i, root, depth + 1)))
            }
            _ => object(s, root, depth),
        },
        _ if s.contains_key("properties") => object(s, root, depth),
        _ => "any".into(),
    }
}

fn union(parts: impl Iterator<Item = String>) -> String {
    let mut seen: Vec<String> = Vec::new();
    for p in parts {
        if !seen.contains(&p) {
            seen.push(p);
        }
    }
    seen.join(" | ")
}

fn object(s: &Map<String, Value>, root: &Map<String, Value>, depth: usize) -> String {
    let Some(props) = s.get("properties").and_then(Value::as_object).filter(|p| !p.is_empty()) else {
        return match s.get("additionalProperties") {
            Some(v @ Value::Object(_)) => format!("Record<string, {}>", ts_type(v, root, depth + 1)),
            _ => "Record<string, any>".into(),
        };
    };
    let required: Vec<&str> =
        s.get("required").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    let fields: Vec<String> = props
        .iter()
        .map(|(k, v)| {
            let opt = if required.contains(&k.as_str()) { "" } else { "?" };
            let doc =
                v.get("description").and_then(Value::as_str).map(|d| format!(" /* {} */", comment(d, 160)));
            format!("{}{opt}: {}{}", quote_key(k), ts_type(v, root, depth + 1), doc.unwrap_or_default())
        })
        .collect();
    format!("{{ {} }}", fields.join("; "))
}

/// The whole API of one server.
pub fn typescript(server: &str, tools: &[ToolInfo]) -> String {
    let mut out = format!("declare const {}: {{\n", ident(server));
    for t in tools {
        let args = ts_type(&Value::Object(t.input.clone()), &t.input, 0);
        let no_required = t.input.get("required").and_then(Value::as_array).is_none_or(Vec::is_empty);
        let ret = t.output.as_ref().map_or("any".into(), |o| ts_type(&Value::Object(o.clone()), o, 0));
        out.push_str(&format!(
            "  /** {}{} */\n  {}(args{}: {args}): Promise<{ret}>;\n",
            comment(&t.description, 400),
            if t.read_only { " (read-only)" } else { "" },
            ident(&t.name),
            if no_required { "?" } else { "" },
        ));
    }
    out.push_str("};\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn generates_types() {
        let input = json!({
            "type": "object",
            "$defs": {"Label": {"type": "object", "properties": {"id": {"type": "integer"}}, "required": ["id"]}},
            "properties": {
                "title": {"type": "string", "description": "The */ title"},
                "state": {"enum": ["open", "closed"]},
                "labels": {"type": "array", "items": {"$ref": "#/$defs/Label"}},
                "due-date": {"type": ["string", "null"]}
            },
            "required": ["title"]
        });
        let t = ToolInfo {
            name: "create-issue".into(),
            description: "Make an issue".into(),
            input: input.as_object().unwrap().clone(),
            output: None,
            read_only: false,
        };
        let ts = typescript("my.server", &[t]);
        assert!(ts.contains("declare const my_server"), "{ts}");
        assert!(ts.contains("create_issue(args: {"), "{ts}");
        assert!(ts.contains("title: string /* The * / title */"), "{ts}");
        assert!(ts.contains(r#"state?: "open" | "closed""#), "{ts}");
        assert!(ts.contains("labels?: Array<{ id: number }>"), "{ts}");
        assert!(ts.contains(r#""due-date"?: string | null"#), "{ts}");
    }

    #[test]
    fn recursive_schemas_end() {
        let input = json!({"type": "object", "properties": {"child": {"$ref": "#"}, "n": {"$ref": "#/$defs/N"}},
            "$defs": {"N": {"type": "object", "properties": {"n": {"$ref": "#/$defs/N"}}}}});
        let m = input.as_object().unwrap();
        assert!(ts_type(&input, m, 0).len() < 1_000);
        assert_eq!(ident("delete"), "delete_");
        assert_eq!(ident("3d"), "_3d");
    }
}
