//! Surface pillar contract rows: MCP stdio server (1 leaf).

use layr_testkit::{Want, Witness::*};

use crate::contract_rows;

contract_rows! {
    row mcp_serve_readonly(leaf: McpServe, requires: TrustedCtime) {
        scene: |w| {
            w.warm_stat_cache()?;
            let payload = concat!(
                r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"c","version":"1"}}}"#, "\n",
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"layr_status","arguments":{}}}"#, "\n",
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"layr_log","arguments":{"limit":2}}}"#, "\n",
            );
            w.layr_stdin(Some(&w.main), ["mcp", "serve"], payload)
        },
        cli: { DbOpens: 7, SqlStatements: 66, FilesStat: 7 => 11, ObjectReads: 5, ObjectBytesHashed: 903 => 1047, ObjectBytesTranscoded: 854 => 999 },
        witness: [Stdout(Want::Contains("\"id\":3"))],
    }
}
