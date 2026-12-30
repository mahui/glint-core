use clap::Parser;
use glint_tap::{run_tap, TapConfig, TapProtocolMode};

#[derive(Parser, Debug)]
#[command(
    name = "glint-tap",
    about = "Zero-blocking stdio MCP & ACP wrapper and pretty terminal logger for Glint"
)]
struct Args {
    /// Client identifier (e.g. claude-code, antigravity, claude-desktop, zed, jetbrains)
    #[arg(long, default_value = "mcp-client", env = "GLINT_CLIENT")]
    client: String,

    /// MCP/ACP server or agent name label
    #[arg(long, default_value = "mcp-server", env = "GLINT_SERVER")]
    server: String,

    /// Local Glint IPC TCP port
    #[arg(long, default_value_t = 9091, env = "GLINT_IPC_PORT")]
    port: u16,

    /// Protocol mode: auto (detects MCP vs ACP), mcp, or acp
    #[arg(long, default_value = "auto", env = "GLINT_TAP_PROTOCOL")]
    protocol: TapProtocolMode,

    /// Standalone open-source pretty colored logger on stderr with rpc_id latency pairing
    #[arg(long, default_value_t = false)]
    pretty: bool,

    /// Target MCP/ACP command and arguments (after `--`)
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    cmd: Vec<String>,
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let command = args.cmd[0].clone();
    let cmd_args = args.cmd[1..].to_vec();

    let code = run_tap(TapConfig {
        client: args.client,
        server: args.server,
        ipc_port: args.port,
        pretty: args.pretty,
        protocol_mode: args.protocol,
        command,
        args: cmd_args,
    })
    .await;

    std::process::exit(code);
}
