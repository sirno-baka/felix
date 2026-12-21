fn main() -> Result<(), Box<dyn std::error::Error>> {
    use popugos::input::*;
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str).unwrap_or("current") {
        "list" => println!("us\nru"),
        "current" => { let s = status()?; println!("{}{}", if s.layout == 0 { "us" } else { "ru" }, if s.active == 0 { " (fallback)" } else { "" }); }
        "set" => { let layout = match args.get(1).map(String::as_str) { Some("us") => 0, Some("ru") => 1, _ => return Err("usage: keymap set us|ru".into()) }; command(SET_LAYOUT, layout)?; }
        "next" => command(NEXT_LAYOUT, 0)?,
        "reload" => command(RELOAD, 0)?,
        _ => return Err("usage: keymap list|current|set us|ru|next|reload".into()),
    }
    Ok(())
}
