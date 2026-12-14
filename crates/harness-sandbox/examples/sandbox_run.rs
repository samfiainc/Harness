//! Run a command under the platform sandbox.
//!
//! ```text
//! cargo run -p harness-sandbox --example sandbox_run -- [OPTIONS] -- COMMAND [ARGS...]
//!
//!   --write DIR     allow writes below DIR (repeatable; switches to workspace-write)
//!   --read DIR      deny reads by default and allow DIR (repeatable)
//!   --deny PATH     make PATH unreadable and unwritable (repeatable)
//!   --net           allow all network access
//!   --tmp MODE      temporary directory handling: private (default), shared or none
//!   --allow-git     allow writes to `.git` inside writable roots
//!   --inherit-env   pass the whole environment through (secrets are still scrubbed)
//!   --print         print the wrapped command line instead of running it
//! ```

use std::process::ExitCode;

use harness_sandbox::{
    EnvPolicy, NetworkPolicy, Sandbox, SandboxCommand, SandboxMode, SandboxPolicy, SpawnOptions,
    TmpDirPolicy,
};
use tokio_util::sync::CancellationToken;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match run().await {
        Ok(code) => code,
        Err(error) => {
            eprintln!("sandbox_run: {error}");
            ExitCode::from(2)
        }
    }
}

async fn run() -> Result<ExitCode, Box<dyn std::error::Error>> {
    let mut arguments = std::env::args().skip(1);
    let mut policy = SandboxPolicy::read_only();
    let mut print = false;
    let mut command = Vec::new();
    while let Some(argument) = arguments.next() {
        let mut value = || arguments.next().ok_or(format!("`{argument}` needs a value"));
        match argument.as_str() {
            "--write" => {
                policy.mode = SandboxMode::WorkspaceWrite;
                policy.writable_roots.push(value()?.into());
            }
            "--read" => policy.readable_roots.get_or_insert_with(Vec::new).push(value()?.into()),
            "--deny" => policy.denied_paths.push(value()?.into()),
            "--net" => policy.network = NetworkPolicy::Allowed,
            "--tmp" => {
                policy.tmp = match value()?.as_str() {
                    "private" => TmpDirPolicy::Private,
                    "shared" => TmpDirPolicy::Shared,
                    "none" => TmpDirPolicy::None,
                    other => return Err(format!("unknown --tmp mode `{other}`").into()),
                }
            }
            "--allow-git" => policy.allow_git_dir_write = true,
            "--inherit-env" => policy.env = EnvPolicy::inherit_all(),
            "--print" => print = true,
            "--" => {
                command.extend(arguments.by_ref());
            }
            other => return Err(format!("unknown option `{other}`").into()),
        }
    }
    let Some((program, args)) = command.split_first() else {
        return Err("usage: sandbox_run [OPTIONS] -- COMMAND [ARGS...]".into());
    };
    let command = SandboxCommand::new(program, std::env::current_dir()?).args(args);
    let sandbox = Sandbox::for_policy(&policy)?;
    if print {
        let wrapped = sandbox.backend().wrap(&command, &policy)?;
        for argument in wrapped.argv() {
            println!("{}", argument.to_string_lossy());
        }
        return Ok(ExitCode::SUCCESS);
    }
    let output =
        sandbox.run(&command, &policy, SpawnOptions::default(), CancellationToken::new()).await?;
    print!("{}", output.stdout.to_string_lossy());
    eprint!("{}", output.stderr.to_string_lossy());
    if let Some(denial) = &output.denial {
        eprintln!(
            "sandbox_run: likely blocked by the sandbox ({:?}): {}",
            denial.kind, denial.evidence
        );
    }
    let code = output.exit.code.or(output.exit.signal.map(|signal| 128 + signal)).unwrap_or(1);
    Ok(ExitCode::from(u8::try_from(code).unwrap_or(1)))
}
