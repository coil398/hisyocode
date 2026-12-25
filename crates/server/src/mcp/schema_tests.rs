use super::*;

#[test]
fn tool_schemas_are_flat_objects_at_the_top_level() {
    for tool in TOOLS {
        let input = schema(tool.name);
        assert_eq!(input["type"], "object", "{}", tool.name);
        assert!(input["properties"].is_object(), "{}", tool.name);
        for keyword in ["oneOf", "anyOf", "allOf"] {
            assert!(input.get(keyword).is_none(), "{} uses {keyword}", tool.name);
        }
    }
    assert_eq!(schema("browser_act")["required"], json!(["action"]));
}
