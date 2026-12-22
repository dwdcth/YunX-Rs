fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cfg = match yunx_web::WebConfig::from_env_and_args(&args) {
        Ok(c) => c,
        Err(e) if e == "HELP" => {
            yunx_web::WebConfig::print_usage("yunx-web");
            return;
        }
        Err(e) => {
            eprintln!("参数错误: {e}");
            yunx_web::WebConfig::print_usage("yunx-web");
            std::process::exit(2);
        }
    };
    let rt = match yunx_web::WebRuntime::init_standalone(cfg.data_dir.clone()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("初始化核心失败: {e}");
            std::process::exit(1);
        }
    };
    if let Err(e) = yunx_web::run_blocking(rt, cfg) {
        eprintln!("运行失败: {e}");
        std::process::exit(1);
    }
}
