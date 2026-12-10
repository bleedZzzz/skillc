//! The handle-based host ABI shared by every compiled skill module.
//!
//! # Value handles
//!
//! Every SSA value is an opaque `i32` **handle** into a host-side table of
//! JSON values. The guest never inspects a handle; it only passes handles
//! back to host calls. JSON parsing, MCP transport, and memory for values
//! live entirely on the host side, keeping the guest free of a JSON parser.
//!
//! # Linear memory layout
//!
//! The module exports one linear `memory`. The guest's image is:
//!
//! ```text
//! [0, data_len)                       static blobs (see `intern` in emit.rs)
//! [data_len, data_len + 4 * slots)    scratch: i32 handle arrays
//! ```
//!
//! Static blobs hold server/tool names, JSONPaths, serialized argument
//! templates, format templates, expected predicate literals, and deopt
//! reasons; every access is a compile-time `(ptr, len)` pair.
//!
//! The scratch region carries runtime handle arrays for the two host calls
//! that take a *list* of values (`call_tool`, `format_string`): slot `k`
//! lives at `data_len + 4 * k`. Before such a call the guest stores the
//! handles there.
//!
//! # Host functions (module `"env"`)
//!
//! | import | signature | contract |
//! |---|---|---|
//! | `get_param` | `(index) -> handle` | JSON value of the skill input at `index`. |
//! | `call_tool` | `(server_ptr, server_len, tool_ptr, tool_len, args_ptr, args_len, handles_ptr, handle_count) -> handle` | Invoke the upstream MCP tool. `args` is a **tagged template** document in which every node is an object with exactly one key: `{"l": <any JSON>}` (literal data, passed through verbatim — including payloads that use a `"$ref"` key), `{"r": <slot>}` (replaced by the value behind handle `handles[slot]`), `{"a": [node, ...]}` (array), or `{"o": [[key, node], ...]}` (object). Because every node is tagged, literal data can never be mistaken for a reference. `handles` = `handle_count` consecutive `i32`s at `handles_ptr`. Returns the response handle. |
//! | `json_extract` | `(source, path_ptr, path_len) -> handle` | JSONPath extraction from the value behind `source`. |
//! | `format_string` | `(template_ptr, template_len, handles_ptr, handle_count) -> handle` | Substitute every `{k}` slot in the template with the JSON encoding of `handles[k]`. |
//! | `eval_json_eq` | `(source, path_ptr, path_len, expected_ptr, expected_len) -> bool` | `1` iff the value at `path` equals the expected JSON literal. |
//! | `eval_json_missing` | `(source, path_ptr, path_len) -> bool` | `1` iff `source` has no value at `path`. |
//! | `eval_json_is` | `(source, schema) -> bool` | `1` iff `source`'s JSON type equals the [`schema_code`]. |
//! | `deopt` | `(reason_ptr, reason_len)` | Abort with the given reason blob. **Never returns to the guest**; the emitter follows every call with `unreachable`. |
//! | `set_return` | `(handle)` | Record the final result handle before `run` returns. |
//!
//! # Entry point
//!
//! The module exports `run() -> i32` and `memory`. `run` returns `0` when the
//! workflow completed (the result handle was passed to `set_return`); a deopt
//! path never returns.

use skillc_ir::JsonType;
use wasm_encoder::ValType;

/// Wasm module name under which the host functions are imported.
pub const HOST_MODULE: &str = "env";

/// Exports of every compiled module.
pub const ENTRY_EXPORT: &str = "run";
pub const MEMORY_EXPORT: &str = "memory";

/// The imported host functions, in fixed order: `(name, i32 params, has i32
/// result)`. The order fixes their function indices (0..) for `call`.
pub const IMPORTS: &[(&str, usize, bool)] = &[
    ("get_param", 1, true),
    ("call_tool", 8, true),
    ("json_extract", 3, true),
    ("format_string", 4, true),
    ("eval_json_eq", 5, true),
    ("eval_json_missing", 3, true),
    ("eval_json_is", 2, true),
    ("deopt", 2, false),
    ("set_return", 1, false),
];

/// Function indices into the import table, for `Instruction::Call`.
pub const GET_PARAM: u32 = 0;
pub const CALL_TOOL: u32 = 1;
pub const JSON_EXTRACT: u32 = 2;
pub const FORMAT_STRING: u32 = 3;
pub const EVAL_JSON_EQ: u32 = 4;
pub const EVAL_JSON_MISSING: u32 = 5;
pub const EVAL_JSON_IS: u32 = 6;
pub const DEOPT: u32 = 7;
pub const SET_RETURN: u32 = 8;

/// Number of imported host functions; the guest `run` function's index.
pub const RUN_FUNC_INDEX: u32 = IMPORTS.len() as u32;

/// Wire code for a [`JsonType`], as passed to `eval_json_is`.
pub fn schema_code(schema: JsonType) -> i32 {
    match schema {
        JsonType::Null => 0,
        JsonType::Bool => 1,
        JsonType::Number => 2,
        JsonType::String => 3,
        JsonType::Array => 4,
        JsonType::Object => 5,
    }
}

/// Function type signature for one import: `n` `i32` params, optional `i32`.
pub fn signature(param_count: usize, has_result: bool) -> (Vec<ValType>, Vec<ValType>) {
    let params = vec![ValType::I32; param_count];
    let results = if has_result {
        vec![ValType::I32]
    } else {
        Vec::new()
    };
    (params, results)
}
