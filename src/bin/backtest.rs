use trade_compliance_classification_engine::backtest::evaluate_release_backtest;

fn main() -> anyhow::Result<()> {
    let report = evaluate_release_backtest()?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    if report.passed {
        Ok(())
    } else {
        std::process::exit(1);
    }
}
