use clap::{Parser, Subcommand, ValueEnum};

use crate::config::ProviderKind;

#[derive(Debug, Parser)]
#[command(
    name = "fagent",
    version,
    about = "Plan and execute natural-language file operations with an approval gate.",
    args_conflicts_with_subcommands = true,
    subcommand_negates_reqs = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    #[arg(value_name = "INSTRUCTION")]
    pub instruction: Option<String>,

    #[arg(long, global = true, value_enum)]
    pub provider: Option<ProviderKind>,

    #[arg(long, global = true)]
    pub model: Option<String>,

    /// Override the LLM config beside the executable with a YAML or JSON file.
    #[arg(long, global = true, value_name = "PATH")]
    pub llm_config: Option<std::path::PathBuf>,

    /// Try an additional provider and model, such as groq:openai/gpt-oss-20b.
    #[arg(long, global = true, value_name = "PROVIDER:MODEL")]
    pub fallback_model: Vec<String>,

    #[arg(long, global = true, default_value_t = 1)]
    pub scan_depth: usize,

    #[arg(long, global = true, default_value_t = false)]
    pub agent: bool,
    #[arg(long, global = true, default_value_t = 30)]
    pub max_turns: usize,
    #[arg(long, global = true, value_enum, default_value_t = ApprovalMode::PerRiskyTool)]
    pub approval_mode: ApprovalMode,

    #[arg(long, global = true, default_value_t = false)]
    pub allow_global: bool,

    #[arg(long, global = true, default_value_t = false)]
    pub permanent_delete: bool,

    #[arg(long, short, global = true, default_value_t = false)]
    pub verbose: bool,
}
#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
pub enum ApprovalMode {
    Auto,
    PerTool,
    PerSession,
    PerRiskyTool,
}

#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    Setup,
}

#[cfg(test)]
mod tests {
    use super::Cli;
    use clap::Parser;

    #[test]
    fn default_scan_depth_is_one() {
        let cli = Cli::parse_from(["fagent", "organize reports"]);
        assert_eq!(cli.scan_depth, 1);
    }

    #[test]
    fn custom_scan_depth_is_respected() {
        let cli = Cli::parse_from(["fagent", "--scan-depth", "4", "organize reports"]);
        assert_eq!(cli.scan_depth, 4);
    }

    #[test]
    fn accepts_groq_provider() {
        let cli = Cli::parse_from(["fagent", "--provider", "groq", "organize reports"]);
        assert_eq!(cli.provider, Some(crate::config::ProviderKind::Groq));
    }
}
