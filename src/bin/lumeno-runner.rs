use std::path::PathBuf;
use std::sync::Arc;

use lumeno::executor::protocol::RunnerKind;
use lumeno::executor::runner::{RunnerOptions, parse_runner_options, run};
use lumeno::executor::tasks::{AiTaskExecutor, GradeTaskExecutor};

async fn run_grade(options: RunnerOptions) -> Result<(), String> {
    let config = options.config_for(RunnerKind::Grade);
    let cache_dir = config.state_dir.join("grade-cache");
    run(config, Arc::new(GradeTaskExecutor::new(cache_dir))).await
}

async fn run_ai(options: RunnerOptions) -> Result<(), String> {
    let config = options.config_for(RunnerKind::Ai);
    let models_root = options
        .models_dir
        .clone()
        .or_else(|| std::env::var_os("LUMENO_MODELS_DIR").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("dist/models"));
    let executor = AiTaskExecutor::new(&models_root, options.batch);
    run(config, Arc::new(executor)).await
}

#[tokio::main]
async fn main() {
    let options = match parse_runner_options() {
        Ok(options) => options,
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(2);
        }
    };
    let grade = options.features.contains(&RunnerKind::Grade);
    let ai = options.features.contains(&RunnerKind::Ai);
    let mut failed = false;

    if grade && ai {
        let (grade_result, ai_result) = tokio::join!(run_grade(options.clone()), run_ai(options));
        if let Err(error) = grade_result {
            eprintln!("grade runner stopped: {error}");
            failed = true;
        }
        if let Err(error) = ai_result {
            eprintln!("AI runner stopped: {error}");
            failed = true;
        }
    } else if grade {
        if let Err(error) = run_grade(options).await {
            eprintln!("grade runner stopped: {error}");
            failed = true;
        }
    } else if ai {
        if let Err(error) = run_ai(options).await {
            eprintln!("AI runner stopped: {error}");
            failed = true;
        }
    }

    if failed {
        std::process::exit(1);
    }
}
