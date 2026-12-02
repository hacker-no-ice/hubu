use std::{
    io::{self, BufReader},
    path::Path,
};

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

    let arguments: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let result = match arguments.as_slice() {
        [] => {
            hubu_unified_mcp::run_stdio_from_env(BufReader::new(io::stdin()), io::stdout().lock())
        }
        [flag, path]
            if flag.to_str() == Some(hubu_unified_mcp::CREDENTIAL_FILE_FLAG)
                && !path.is_empty() =>
        {
            hubu_unified_mcp::run_stdio_with_credential_file(
                Path::new(path),
                BufReader::new(io::stdin()),
                io::stdout().lock(),
            )
        }
        // Never start with an ambient bearer when the caller asked for
        // something this binary does not understand.
        _ => {
            eprintln!(
                "hubu-unified-mcp: unsupported startup arguments; expected none or `{} <path>`",
                hubu_unified_mcp::CREDENTIAL_FILE_FLAG
            );
            std::process::exit(2);
        }
    };
    if let Err(error) = result {
        eprintln!("hubu-unified-mcp: {error}");
        std::process::exit(1);
    }
}
