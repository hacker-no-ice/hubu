use std::io::{self, BufReader};

fn main() {
    if std::env::args()
        .nth(1)
        .is_some_and(|argument| matches!(argument.as_str(), "version" | "--version" | "-V"))
    {
        println!(
            "{}",
            serde_json::json!({
                "product": "hubu-unified-mcp",
                "product_version": hubu_unified_mcp::product_version(),
                "source_commit": hubu_unified_mcp::source_commit(),
                "executor_contract": hubu_unified_mcp::EXECUTOR_CONTRACT_VERSION,
                "unified_mcp_contract": hubu_unified_mcp::UNIFIED_CONTRACT_VERSION,
            })
        );
        return;
    }

    if std::env::args().nth(1).as_deref() == Some("artifact") {
        match hubu_unified_mcp::run_artifact_from_env(std::env::args().skip(2).collect()) {
            Ok(result) => println!("{result}"),
            Err(error) => {
                eprintln!("hubu-unified-mcp artifact: {error}");
                std::process::exit(1);
            }
        }
        return;
    }

    if std::env::args().nth(1).as_deref() == Some("gallery") {
        match hubu_unified_mcp::run_gallery_from_env(std::env::args().skip(2).collect()) {
            Ok(result) => println!("{result}"),
            Err(error) => {
                eprintln!("hubu-unified-mcp gallery: {error}");
                std::process::exit(1);
            }
        }
        return;
    }

    // Never silently start with an ambient bearer when a caller requested
    // a credential-file launch that this binary does not implement.
    if std::env::args_os().nth(1).is_some() {
        eprintln!("hubu-unified-mcp: unsupported startup argument; per-agent setup requires an MCP build with --credential-file support");
        std::process::exit(2);
    }

    if let Err(error) =
        hubu_unified_mcp::run_stdio_from_env(BufReader::new(io::stdin()), io::stdout().lock())
    {
        eprintln!("hubu-unified-mcp: {error}");
        std::process::exit(1);
    }
}
