mod embed;
mod parse;
fn main() -> anyhow::Result<()> {
    // temporary dump for experiments
    let args: Vec<String> = std::env::args().collect();
    match args[1].as_str() {
        "parse" => {
            for f in std::io::stdin().lines() {
                let f = f?;
                if !parse::is_source(&f) { continue; }
                let Ok(src) = std::fs::read_to_string(&f) else { continue };
                for x in parse::parse(&f, &src) {
                    println!("{}", serde_json::json!({"path":&*x.path,"name":x.name,"owner":x.owner,"line":x.line,"end":x.end,"group":format!("{:?}",x.group),"code":x.code,"tokens":x.tokens,"body":x.body.iter().map(|b|format!("{b:02x}")).collect::<String>(),"stub":x.stub,"test":x.test,"intended":x.intended}));
                }
            }
        }
        "embed" => {
            let mut e = embed::Embedder::load(args[2].as_ref(), args[3].parse()?)?;
            let texts: Vec<String> = std::io::stdin().lines().map(|l| serde_json::from_str(&l.unwrap()).unwrap()).collect();
            let mut order: Vec<usize> = (0..texts.len()).collect();
            order.sort_by_key(|i| texts[*i].len());
            let mut out = vec![vec![]; texts.len()];
            let t = std::time::Instant::now();
            let mut i = 0;
            while i < order.len() {
                let refs: Vec<&str> = order[i..].iter().take(64).map(|j| texts[*j].as_str()).collect();
                for v in e.embed_some(&refs)? { out[order[i]] = v; i += 1; }
            }
            eprintln!("{} texts in {:?}", texts.len(), t.elapsed());
            use std::io::Write;
            let mut o = std::io::BufWriter::new(std::io::stdout());
            for v in out { for x in v { o.write_all(&x.to_le_bytes())?; } }
        }
        _ => {}
    }
    Ok(())
}
