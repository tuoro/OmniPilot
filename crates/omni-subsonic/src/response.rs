//! 类型化响应节点树：同一棵树同时序列化为 Subsonic JSON 与 XML。
//!
//! 属性（`Field::Attr`）在 JSON 中成为对象字段、在 XML 中成为元素属性；子节点
//! （`Field::Child`）与数组（`Field::List` / `Field::ScalarList`）在 JSON 中成为
//! 嵌套对象/数组，在 XML 中成为嵌套元素/重复元素。数值与布尔在 JSON 中保持原生
//! 类型，在 XML 中序列化为文本。
//!
//! 所有 XML 文本与属性值统一经过 [`escape_xml_into`]：转义 `& < > " '`，并把
//! XML 1.0 不允许的控制字符替换为 `U+FFFD`，因此 DTO 中的任意标签文本都不可能
//! 注入标记或属性。

use serde_json::{Map, Value};

/// OpenSubsonic 协议版本号。
pub(crate) const SUBSONIC_VERSION: &str = "1.16.1";
/// 响应信封中的服务器类型标识。
pub(crate) const SERVER_TYPE: &str = "OmniPilot";
/// XML 根元素的命名空间（按协议约定）。
pub(crate) const XML_NAMESPACE: &str = "http://subsonic.org/rels";

/// 输出格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutputFormat {
    /// `f=json`。
    Json,
    /// `f=xml` 或省略 `f`（默认）。
    Xml,
}

impl OutputFormat {
    /// 渲染完整响应信封的文本主体。
    pub(crate) fn render(self, root: &Node) -> String {
        match self {
            Self::Json => render_json(root),
            Self::Xml => render_xml(root, Some(XML_NAMESPACE)),
        }
    }

    /// 响应 `Content-Type`。
    pub(crate) const fn content_type(self) -> &'static str {
        match self {
            Self::Json => "application/json; charset=utf-8",
            Self::Xml => "application/xml; charset=utf-8",
        }
    }
}

/// JSON 中保持原生类型的标量值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Scalar {
    /// 字符串。
    Str(String),
    /// 整数。
    Int(i64),
    /// 布尔。
    Bool(bool),
}

impl Scalar {
    fn to_json(&self) -> Value {
        match self {
            Self::Str(value) => Value::String(value.clone()),
            Self::Int(value) => Value::from(*value),
            Self::Bool(value) => Value::Bool(*value),
        }
    }

    fn xml_text(&self) -> String {
        match self {
            Self::Str(value) => value.clone(),
            Self::Int(value) => value.to_string(),
            Self::Bool(value) => {
                if *value {
                    "true".to_owned()
                } else {
                    "false".to_owned()
                }
            }
        }
    }
}

impl From<&str> for Scalar {
    fn from(value: &str) -> Self {
        Self::Str(value.to_owned())
    }
}

impl From<String> for Scalar {
    fn from(value: String) -> Self {
        Self::Str(value)
    }
}

impl From<i64> for Scalar {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

impl From<bool> for Scalar {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

/// 节点树中的一个字段。
#[derive(Debug, Clone)]
pub(crate) enum Field {
    /// 属性：JSON 字段 / XML 属性。
    Attr {
        /// 字段名。
        name: &'static str,
        /// 标量值。
        value: Scalar,
    },
    /// 单个子元素：JSON 嵌套对象 / XML 子元素。
    Child(Node),
    /// 子元素数组：JSON 数组 / XML 重复子元素。
    ///
    /// `name` 是 JSON 字段名；XML 使用每个子节点自身的 `name`，构造时应保持二者一致。
    List {
        /// JSON 字段名。
        name: &'static str,
        /// 子节点。
        nodes: Vec<Node>,
    },
    /// 标量数组：JSON 标量数组 / XML 重复的文本元素。
    ScalarList {
        /// JSON 字段名与 XML 元素名。
        name: &'static str,
        /// 标量值。
        values: Vec<Scalar>,
    },
}

/// 响应节点（元素名 + 有序字段）。
#[derive(Debug, Clone)]
pub(crate) struct Node {
    /// 元素名。
    pub(crate) name: &'static str,
    /// 字段（属性/子节点/数组），顺序即 XML 输出顺序。
    pub(crate) fields: Vec<Field>,
}

impl Node {
    /// 创建空节点。
    pub(crate) fn new(name: &'static str) -> Self {
        Self {
            name,
            fields: Vec::new(),
        }
    }

    /// 创建仅承载顶层字段的载荷容器（名称不参与信封渲染）。
    pub(crate) fn payload() -> Self {
        Self::new("")
    }

    /// 追加属性。
    pub(crate) fn attr(mut self, name: &'static str, value: impl Into<Scalar>) -> Self {
        self.fields.push(Field::Attr {
            name,
            value: value.into(),
        });
        self
    }

    /// 追加单个子节点（字段名取子节点自身的 `name`）。
    pub(crate) fn child(mut self, node: Node) -> Self {
        self.fields.push(Field::Child(node));
        self
    }

    /// 追加子节点数组。
    pub(crate) fn list(mut self, name: &'static str, nodes: Vec<Node>) -> Self {
        self.fields.push(Field::List { name, nodes });
        self
    }

    /// 追加标量数组。
    pub(crate) fn scalar_list(mut self, name: &'static str, values: Vec<Scalar>) -> Self {
        self.fields.push(Field::ScalarList { name, values });
        self
    }

    /// 把另一个节点的字段合并进当前节点（用于信封拼装载荷）。
    pub(crate) fn merge(mut self, other: Node) -> Self {
        self.fields.extend(other.fields);
        self
    }
}

/// 构造成功信封（`status="ok"` + 公共协议头 + 载荷字段）。
pub(crate) fn ok_envelope(server_version: &str, payload: Node) -> Node {
    Node::new("subsonic-response")
        .attr("status", "ok")
        .attr("version", SUBSONIC_VERSION)
        .attr("type", SERVER_TYPE)
        .attr("serverVersion", server_version)
        .attr("openSubsonic", true)
        .merge(payload)
}

/// 构造失败信封（`status="failed"` + 公共协议头 + `error` 子节点）。
pub(crate) fn failed_envelope(server_version: &str, code: i64, message: &str) -> Node {
    Node::new("subsonic-response")
        .attr("status", "failed")
        .attr("version", SUBSONIC_VERSION)
        .attr("type", SERVER_TYPE)
        .attr("serverVersion", server_version)
        .attr("openSubsonic", true)
        .child(
            Node::new("error")
                .attr("code", code)
                .attr("message", message),
        )
}

/// 将 XML 特殊字符写入输出缓冲区；XML 1.0 非法控制字符替换为 `U+FFFD`。
pub(crate) fn escape_xml_into(input: &str, out: &mut String) {
    for character in input.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(character),
            c if (c as u32) < 0x20 || c == '\u{FFFE}' || c == '\u{FFFF}' => out.push('\u{FFFD}'),
            c => out.push(c),
        }
    }
}

/// 转义单个 XML 文本/属性值（供测试与需要独立字符串的调用方使用）。
#[cfg(test)]
pub(crate) fn escape_xml(input: &str) -> String {
    let mut out = String::new();
    escape_xml_into(input, &mut out);
    out
}

/// 将节点树序列化为 Subsonic JSON：`{"<root.name>": {...}}`。
pub(crate) fn render_json(root: &Node) -> String {
    let mut map = Map::new();
    map.insert(root.name.to_owned(), node_to_json(root));
    serde_json::to_string(&Value::Object(map)).unwrap_or_else(|_| String::from("{}"))
}

fn node_to_json(node: &Node) -> Value {
    let mut map = Map::new();
    for field in &node.fields {
        match field {
            Field::Attr { name, value } => {
                map.insert((*name).to_owned(), value.to_json());
            }
            Field::Child(child) => {
                map.insert(child.name.to_owned(), node_to_json(child));
            }
            Field::List { name, nodes } => {
                map.insert(
                    (*name).to_owned(),
                    Value::Array(nodes.iter().map(node_to_json).collect()),
                );
            }
            Field::ScalarList { name, values } => {
                map.insert(
                    (*name).to_owned(),
                    Value::Array(values.iter().map(Scalar::to_json).collect()),
                );
            }
        }
    }
    Value::Object(map)
}

/// 将节点树序列化为 XML（无 XML 声明；根元素可附加命名空间）。
pub(crate) fn render_xml(root: &Node, xmlns: Option<&str>) -> String {
    let mut out = String::new();
    write_xml_node(&mut out, root, xmlns);
    out
}

fn write_xml_node(out: &mut String, node: &Node, xmlns: Option<&str>) {
    out.push('<');
    out.push_str(node.name);
    if let Some(namespace) = xmlns {
        out.push_str(" xmlns=\"");
        escape_xml_into(namespace, out);
        out.push('"');
    }
    for field in &node.fields {
        if let Field::Attr { name, value } = field {
            out.push(' ');
            out.push_str(name);
            out.push_str("=\"");
            escape_xml_into(&value.xml_text(), out);
            out.push('"');
        }
    }
    let has_children = node
        .fields
        .iter()
        .any(|field| !matches!(field, Field::Attr { .. }));
    if !has_children {
        out.push_str("/>");
        return;
    }
    out.push('>');
    for field in &node.fields {
        match field {
            Field::Attr { .. } => {}
            Field::Child(child) => write_xml_node(out, child, None),
            Field::List { nodes, .. } => {
                for child in nodes {
                    write_xml_node(out, child, None);
                }
            }
            Field::ScalarList { name, values } => {
                for value in values {
                    out.push('<');
                    out.push_str(name);
                    out.push('>');
                    escape_xml_into(&value.xml_text(), out);
                    out.push_str("</");
                    out.push_str(name);
                    out.push('>');
                }
            }
        }
    }
    out.push_str("</");
    out.push_str(node.name);
    out.push('>');
}

#[cfg(test)]
mod tests {
    use super::{Node, Scalar, escape_xml, failed_envelope, ok_envelope, render_json, render_xml};

    #[test]
    fn escape_xml_covers_all_five_markup_characters() {
        assert_eq!(
            escape_xml("a&b<c>d\"e'f"),
            "a&amp;b&lt;c&gt;d&quot;e&apos;f"
        );
    }

    #[test]
    fn escape_xml_leaves_plain_text_untouched() {
        assert_eq!(escape_xml("普通文本 123"), "普通文本 123");
    }

    #[test]
    fn escape_xml_replaces_illegal_control_characters() {
        assert_eq!(
            escape_xml("a\u{0}b\u{1}c\u{8}d"),
            "a\u{FFFD}b\u{FFFD}c\u{FFFD}d"
        );
        assert_eq!(escape_xml("tab\tline\nreturn\r"), "tab\tline\nreturn\r");
    }

    #[test]
    fn xml_attributes_and_text_are_escaped_without_injection() {
        let payload = Node::new("evil")
            .attr("title", "\"><script>alert('x')</script>&")
            .child(Node::new("child").attr("name", "a&b").attr("value", "1"));
        let xml = render_xml(&payload, Some("http://subsonic.org/rels"));
        assert!(xml.starts_with("<evil xmlns=\"http://subsonic.org/rels\" title=\""));
        assert!(xml.contains("&quot;&gt;&lt;script&gt;alert(&apos;x&apos;)&lt;/script&gt;&amp;"));
        assert!(!xml.contains("<script>"));
        assert!(xml.contains("name=\"a&amp;b\""));
        assert!(xml.ends_with("</evil>"));
    }

    #[test]
    fn xml_scalar_list_escapes_text_elements() {
        let node = Node::new("ext")
            .attr("name", "apiKeyAuthentication")
            .scalar_list("versions", vec![Scalar::Int(1)]);
        assert_eq!(
            render_xml(&node, None),
            "<ext name=\"apiKeyAuthentication\"><versions>1</versions></ext>"
        );
        let node = Node::new("ext").scalar_list("versions", vec![Scalar::Str("<1&2>".to_owned())]);
        assert_eq!(
            render_xml(&node, None),
            "<ext><versions>&lt;1&amp;2&gt;</versions></ext>"
        );
    }

    #[test]
    fn json_preserves_numbers_booleans_arrays_and_nesting() {
        let payload = Node::new("song")
            .attr("id", "tr-1")
            .attr("isDir", false)
            .attr("size", 1024_i64)
            .attr("title", "A & B <c>");
        let envelope = ok_envelope("9.9.9", payload);
        let json = render_json(&envelope);
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        let root = &parsed["subsonic-response"];
        assert_eq!(root["status"], "ok");
        assert_eq!(root["version"], "1.16.1");
        assert_eq!(root["type"], "OmniPilot");
        assert_eq!(root["serverVersion"], "9.9.9");
        assert_eq!(root["openSubsonic"], true);
        assert_eq!(root["isDir"], false);
        assert_eq_int(&root["size"], 1024);
        assert_eq!(root["title"], "A & B <c>");
    }

    fn assert_eq_int(value: &serde_json::Value, expected: i64) {
        assert_eq!(value.as_i64(), Some(expected));
    }

    #[test]
    fn json_arrays_keep_empty_lists_and_repeated_children() {
        let payload = Node::new("albumList2").list(
            "album",
            vec![
                Node::new("album").attr("id", "al-1"),
                Node::new("album").attr("id", "al-2"),
            ],
        );
        let json = render_json(&payload);
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        assert_eq!(
            parsed["albumList2"]["album"].as_array().map(Vec::len),
            Some(2)
        );
        assert_eq!(parsed["albumList2"]["album"][0]["id"], "al-1");

        let empty = render_json(&Node::new("albumList2").list("album", Vec::new()));
        let parsed: serde_json::Value = serde_json::from_str(&empty).expect("valid json");
        assert_eq!(
            parsed["albumList2"]["album"].as_array().map(Vec::len),
            Some(0)
        );
    }

    #[test]
    fn xml_lists_repeat_child_elements() {
        let node = Node::new("albumList2").list(
            "album",
            vec![
                Node::new("album").attr("id", "al-1"),
                Node::new("album").attr("id", "al-2"),
            ],
        );
        assert_eq!(
            render_xml(&node, None),
            "<albumList2><album id=\"al-1\"/><album id=\"al-2\"/></albumList2>"
        );
        assert_eq!(
            render_xml(&Node::new("albumList2").list("album", Vec::new()), None),
            "<albumList2></albumList2>"
        );
    }

    #[test]
    fn failed_envelope_contains_typed_error_code_and_escaped_message() {
        let envelope = failed_envelope("1.0.0", 40, "Wrong username or <password> & \"quotes\"");
        let json = render_json(&envelope);
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        let root = &parsed["subsonic-response"];
        assert_eq!(root["status"], "failed");
        assert_eq!(root["error"]["code"].as_i64(), Some(40));
        assert_eq!(
            root["error"]["message"],
            "Wrong username or <password> & \"quotes\""
        );
        let xml = render_xml(&envelope, Some("http://subsonic.org/rels"));
        assert!(xml.contains("status=\"failed\""));
        assert!(xml.contains("code=\"40\""));
        assert!(xml.contains("&lt;password&gt;"));
        assert!(!xml.contains("<password>"));
    }

    #[test]
    fn envelope_merges_payload_fields_without_wrapping() {
        let envelope = ok_envelope(
            "1.0.0",
            Node::new("license").child(Node::new("license").attr("valid", true)),
        );
        let parsed: serde_json::Value =
            serde_json::from_str(&render_json(&envelope)).expect("valid json");
        assert_eq!(parsed["subsonic-response"]["license"]["valid"], true);
    }
}
