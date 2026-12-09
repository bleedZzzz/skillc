//! Serialization round-trips (JSON + binary) for the IR types.

use crate::*;
use serde::de::DeserializeOwned;
use serde::Serialize;

fn round_trip_json<T>(value: &T)
where
    T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let json = serde_json::to_string(value).expect("serialize to JSON");
    let back: T = serde_json::from_str(&json).expect("deserialize from JSON");
    assert_eq!(&back, value, "JSON round-trip changed the value: {json}");
}

fn round_trip_binary<T>(value: &T)
where
    T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let bytes = rmp_serde::to_vec(value).expect("serialize to MessagePack");
    let back: T = rmp_serde::from_slice(&bytes).expect("deserialize from MessagePack");
    assert_eq!(&back, value, "binary round-trip changed the value");
}

#[test]
fn json_type_round_trips_lowercase() {
    for (t, json) in [
        (JsonType::Null, "\"null\""),
        (JsonType::Bool, "\"bool\""),
        (JsonType::Number, "\"number\""),
        (JsonType::String, "\"string\""),
        (JsonType::Array, "\"array\""),
        (JsonType::Object, "\"object\""),
    ] {
        assert_eq!(serde_json::to_string(&t).unwrap(), json);
        round_trip_json(&t);
    }
}

#[test]
fn ids_are_transparent_in_json() {
    assert_eq!(serde_json::to_string(&ValueId(7)).unwrap(), "7");
    assert_eq!(serde_json::to_string(&BlockId(3)).unwrap(), "3");
}

#[test]
fn every_op_round_trips_json_and_binary() {
    let ops = vec![
        IrOp::Param {
            index: 0,
            schema: JsonType::Number,
        },
        IrOp::CallTool {
            server: "github-mcp".into(),
            tool: "create_issue".into(),
            args_template: ValueTemplate::Object(
                [
                    ("title".into(), ValueTemplate::Literal("hi".into())),
                    (
                        "labels".into(),
                        ValueTemplate::Array(vec![
                            ValueTemplate::Literal("bug".into()),
                            ValueTemplate::Ref { id: ValueId(0) },
                        ]),
                    ),
                ]
                .into_iter()
                .collect(),
            ),
        },
        IrOp::JsonExtract {
            source: ValueId(0),
            path: "$.result.id".into(),
        },
        IrOp::FormatString {
            template: "issue {0}".into(),
            args: vec![ValueId(0)],
        },
        IrOp::Guard {
            condition: Predicate::JsonEq {
                source: ValueId(0),
                path: "$.ok".into(),
                expected: serde_json::json!(true),
            },
            on_fail: DeoptReason::PredicateFailed {
                detail: "missing ok flag".into(),
            },
        },
        IrOp::Guard {
            condition: Predicate::JsonIs {
                source: ValueId(0),
                schema: JsonType::Number,
            },
            on_fail: DeoptReason::PredicateFailed {
                detail: "type drift".into(),
            },
        },
        IrOp::Branch {
            condition: Predicate::JsonMissing {
                source: ValueId(0),
                path: "$.x".into(),
            },
            then_block: BlockId(1),
            else_block: BlockId(2),
        },
        IrOp::Return { value: ValueId(0) },
    ];
    for op in &ops {
        round_trip_json(op);
        round_trip_binary(op);
    }
}

#[test]
fn op_json_is_tagged_with_op_field() {
    let json = serde_json::to_string(&IrOp::Param {
        index: 0,
        schema: JsonType::String,
    })
    .unwrap();
    assert_eq!(json, r#"{"op":"param","index":0,"schema":"string"}"#);
}

#[test]
fn function_round_trips_json_and_binary() {
    let function = Function {
        blocks: vec![
            Block {
                ops: vec![
                    IrOp::Param {
                        index: 0,
                        schema: JsonType::Object,
                    },
                    IrOp::Branch {
                        condition: Predicate::JsonEq {
                            source: ValueId(0),
                            path: "$.kind".into(),
                            expected: serde_json::json!("search"),
                        },
                        then_block: BlockId(1),
                        else_block: BlockId(2),
                    },
                ],
            },
            Block {
                ops: vec![IrOp::Return { value: ValueId(0) }],
            },
            Block {
                ops: vec![
                    IrOp::CallTool {
                        server: "github-mcp".into(),
                        tool: "create_issue".into(),
                        args_template: ValueTemplate::Ref { id: ValueId(0) },
                    },
                    IrOp::Return { value: ValueId(3) },
                ],
            },
        ],
    };
    round_trip_json(&function);
    round_trip_binary(&function);
}

#[test]
fn deopt_reason_round_trips_and_displays() {
    let reasons = [
        DeoptReason::PredicateFailed {
            detail: "shape mismatch".into(),
        },
        DeoptReason::CapabilityMissing {
            capability: "write:issues".into(),
        },
    ];
    for reason in &reasons {
        round_trip_json(reason);
        round_trip_binary(reason);
    }
    assert_eq!(reasons[0].to_string(), "predicate failed: shape mismatch");
    assert_eq!(reasons[1].to_string(), "missing capability: write:issues");
}

#[test]
fn template_refs_use_the_reserved_dollar_ref_key() {
    let t: ValueTemplate = serde_json::from_str(r#"{"$ref": 3}"#).unwrap();
    assert_eq!(t, ValueTemplate::Ref { id: ValueId(3) });
    assert_eq!(serde_json::to_string(&t).unwrap(), r#"{"$ref":3}"#);

    let literal: ValueTemplate = serde_json::from_str("42").unwrap();
    assert_eq!(literal, ValueTemplate::Literal(serde_json::json!(42)));

    let nested: ValueTemplate = serde_json::from_str(r#"{"q": {"$ref": 1}, "n": 5}"#).unwrap();
    assert_eq!(
        nested,
        ValueTemplate::Object(
            [
                ("q".into(), ValueTemplate::Ref { id: ValueId(1) }),
                ("n".into(), ValueTemplate::Literal(serde_json::json!(5))),
            ]
            .into_iter()
            .collect()
        )
    );
}

#[test]
fn template_round_trips_binary() {
    let templates = [
        ValueTemplate::Ref { id: ValueId(1) },
        ValueTemplate::Literal(serde_json::json!("plain")),
        ValueTemplate::Array(vec![
            ValueTemplate::Literal(serde_json::json!(2)),
            ValueTemplate::Ref { id: ValueId(0) },
        ]),
        ValueTemplate::Object(
            [(
                "a".into(),
                ValueTemplate::Array(vec![
                    ValueTemplate::Literal(serde_json::json!(1)),
                    ValueTemplate::Literal(serde_json::json!("x")),
                    ValueTemplate::Literal(serde_json::Value::Null),
                ]),
            )]
            .into_iter()
            .collect(),
        ),
        ValueTemplate::Object(
            [(
                "k".into(),
                ValueTemplate::Object(
                    [("inner".into(), ValueTemplate::Ref { id: ValueId(2) })]
                        .into_iter()
                        .collect(),
                ),
            )]
            .into_iter()
            .collect(),
        ),
    ];
    for template in &templates {
        round_trip_binary(template);
    }
}

#[test]
fn template_deserialization_canonicalizes_objects() {
    let t: ValueTemplate = serde_json::from_str(r#"{"a": [1, "x", null]}"#).unwrap();
    assert_eq!(
        t,
        ValueTemplate::Object(
            [("a".into(), ValueTemplate::Array(vec![
                ValueTemplate::Literal(serde_json::json!(1)),
                ValueTemplate::Literal(serde_json::json!("x")),
                ValueTemplate::Literal(serde_json::Value::Null),
            ]))]
            .into_iter()
            .collect()
        )
    );

    // A non-numeric "$ref" value is not a reference, just a literal object.
    let t: ValueTemplate = serde_json::from_str(r#"{"$ref": {"deep": 1}}"#).unwrap();
    assert_eq!(
        t,
        ValueTemplate::Object(
            [(
                "$ref".into(),
                ValueTemplate::Object(
                    [(
                        "deep".into(),
                        ValueTemplate::Literal(serde_json::json!(1)),
                    )]
                    .into_iter()
                    .collect(),
                ),
            )]
            .into_iter()
            .collect()
        )
    );
}
