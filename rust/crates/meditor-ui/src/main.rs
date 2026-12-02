slint::include_modules!();

fn main() -> anyhow::Result<()> {
    let _window = CheckWindow::new().map_err(anyhow::Error::msg)?;
    Ok(())
}
