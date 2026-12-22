//! Runs the model's script in an embedded QuickJS engine.
//!
//! The engine has no filesystem, network, timers or modules. The only way out
//! is `__call(server, tool, args)`, which goes to [`HostCall`].

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use async_trait::async_trait;
use rquickjs::prelude::{Async, Func};
use rquickjs::{AsyncContext, AsyncRuntime, CatchResultExt, Promise};
use serde_json::{Value, json};

const MEMORY: usize = 64 * 1024 * 1024;
const STACK: usize = 512 * 1024;
const MAX_CALLS: u64 = 200;
const MAX_LOG: usize = 20_000;

#[async_trait]
pub trait HostCall: Send + Sync + 'static {
    async fn call(&self, server: &str, tool: &str, args: Value) -> anyhow::Result<Value>;
}

#[derive(Debug, Default)]
pub struct Outcome {
    pub logs: String,
    pub result: Value,
}

/// `namespaces`: JS name → (server, [(JS method, tool)]).
pub type Namespaces = Vec<(String, String, Vec<(String, String)>)>;

/// Tells the engine to stop when the turn is cancelled (`/stop`).
struct CancelOnDrop(Arc<AtomicBool>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// `cpu` limits how long the script may compute between host calls; waiting
/// for a host call (or for the owner's approval) doesn't count.
pub async fn run(
    code: String,
    ns: Namespaces,
    host: Arc<dyn HostCall>,
    cpu: Duration,
) -> anyhow::Result<Outcome> {
    let cancelled = Arc::new(AtomicBool::new(false));
    let _guard = CancelOnDrop(cancelled.clone());
    let handle = tokio::runtime::Handle::current();
    // The engine isn't Send, so it lives on its own blocking thread.
    tokio::task::spawn_blocking(move || handle.block_on(run_here(code, ns, host, cpu, cancelled)))
        .await
        .context("script engine crashed")?
}

async fn run_here(
    code: String,
    ns: Namespaces,
    host: Arc<dyn HostCall>,
    cpu: Duration,
    cancelled: Arc<AtomicBool>,
) -> anyhow::Result<Outcome> {
    let rt = AsyncRuntime::new()?;
    rt.set_memory_limit(MEMORY).await;
    rt.set_max_stack_size(STACK).await;
    let started = Instant::now();
    let deadline = Arc::new(AtomicU64::new(cpu.as_millis() as u64));
    {
        let (deadline, cancelled) = (deadline.clone(), cancelled.clone());
        rt.set_interrupt_handler(Some(Box::new(move || {
            cancelled.load(Ordering::Relaxed)
                || started.elapsed().as_millis() as u64 > deadline.load(Ordering::Relaxed)
        })))
        .await;
    }
    let ctx = AsyncContext::full(&rt).await?;
    let logs = Arc::new(Mutex::new(String::new()));
    let calls = Arc::new(AtomicU64::new(0));

    let mut prelude = String::from(
        "globalThis.console = { log: (...a) => __log(a.map(x => typeof x === 'string' ? x : JSON.stringify(x)).join(' ')) };\n\
         console.error = console.warn = console.info = console.log;\n\
         const __host = async (s, t, a) => { const r = JSON.parse(await __call(s, t, JSON.stringify(a ?? {})));\n\
           if ('error' in r) throw new Error(r.error); return r.ok; };\n",
    );
    for (js, server, tools) in &ns {
        prelude.push_str(&format!("globalThis[{}] = Object.freeze({{\n", json!(js)));
        for (method, tool) in tools {
            prelude.push_str(&format!("  {method}: (a) => __host({}, {}, a),\n", json!(server), json!(tool)));
        }
        prelude.push_str("});\n");
    }
    let source = format!(
        "{prelude}(async () => {{\n{code}\n}})().then(v => JSON.stringify(v === undefined ? null : v) ?? 'null')"
    );

    let result: Result<String, String> = {
        let logs = logs.clone();
        ctx.async_with(async move |ctx| {
            let log = move |line: String| {
                let mut l = logs.lock().expect("lock");
                if l.len() < MAX_LOG {
                    l.push_str(&line);
                    l.push('\n');
                }
            };
            let call = move |server: String, tool: String, args: String| {
                let (host, calls, deadline) = (host.clone(), calls.clone(), deadline.clone());
                let cancelled = cancelled.clone();
                async move {
                    let out = if cancelled.load(Ordering::Relaxed) {
                        Err(anyhow::anyhow!("cancelled"))
                    } else if calls.fetch_add(1, Ordering::Relaxed) >= MAX_CALLS {
                        Err(anyhow::anyhow!("too many calls in one script (max {MAX_CALLS})"))
                    } else {
                        let args = serde_json::from_str(&args).unwrap_or(Value::Null);
                        host.call(&server, &tool, args).await
                    };
                    deadline.store((started.elapsed() + cpu).as_millis() as u64, Ordering::Relaxed);
                    let v = match out {
                        Ok(v) => json!({"ok": v}),
                        Err(e) => json!({"error": format!("{e:#}")}),
                    };
                    Ok::<String, rquickjs::Error>(v.to_string())
                }
            };
            let run = async {
                ctx.globals().set("__log", Func::from(log)).catch(&ctx).map_err(|e| e.to_string())?;
                ctx.globals()
                    .set("__call", Func::from(Async(call)))
                    .catch(&ctx)
                    .map_err(|e| e.to_string())?;
                let p: Promise = ctx.eval(source).catch(&ctx).map_err(|e| e.to_string())?;
                p.into_future::<String>().await.catch(&ctx).map_err(|e| e.to_string())
            };
            run.await
        })
        .await
        .unwrap_or_else(|e| Err(format!("{e:?}")))
    };
    let logs = std::mem::take(&mut *logs.lock().expect("lock"));
    match result {
        Ok(s) => Ok(Outcome { logs, result: serde_json::from_str(&s).unwrap_or(Value::Null) }),
        Err(e) => {
            let hint = if e.contains("interrupted") {
                format!(" (stopped: it computed for more than {}s)", cpu.as_secs())
            } else {
                String::new()
            };
            let logs = if logs.is_empty() { logs } else { format!("\nOutput before the error:\n{logs}") };
            bail!("script failed: {}{hint}{logs}", e.trim())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo;
    #[async_trait]
    impl HostCall for Echo {
        async fn call(&self, server: &str, tool: &str, args: Value) -> anyhow::Result<Value> {
            if tool == "boom" {
                bail!("server said no");
            }
            tokio::time::sleep(Duration::from_millis(args["ms"].as_u64().unwrap_or(0))).await;
            Ok(json!({"from": format!("{server}.{tool}"), "args": args}))
        }
    }

    fn ns() -> Namespaces {
        vec![(
            "srv".into(),
            "srv".into(),
            vec![("echo".into(), "echo".into()), ("boom".into(), "boom".into())],
        )]
    }

    async fn js(code: &str) -> anyhow::Result<Outcome> {
        run(code.into(), ns(), Arc::new(Echo), Duration::from_millis(500)).await
    }

    #[tokio::test]
    async fn chains_and_parallelizes_calls() {
        let o = js("const a = await srv.echo({n: 1});\nconst many = await Promise.all([2,3].map(n => srv.echo({n})));\n\
                    console.log('got', a);\nreturn many.map(m => m.args.n).concat(a.from);")
            .await
            .unwrap();
        assert_eq!(o.result, json!([2, 3, "srv.echo"]));
        assert!(o.logs.starts_with("got {"));
    }

    #[tokio::test]
    async fn errors_are_catchable_and_reported() {
        let o = js("try { await srv.boom({}) } catch (e) { return e.message }").await.unwrap();
        assert_eq!(o.result, json!("server said no"));
        assert!(js("await srv.boom({})").await.unwrap_err().to_string().contains("server said no"));
        assert!(js("this is not js").await.is_err());
        assert_eq!(js("1 + 1").await.unwrap().result, Value::Null);
    }

    #[tokio::test]
    async fn no_way_out_and_limits_hold() {
        let o =
            js("return [typeof fetch, typeof require, typeof process, typeof Deno, typeof std, typeof os]")
                .await
                .unwrap();
        assert_eq!(o.result, json!(vec!["undefined"; 6]));
        assert!(js("await import('fs')").await.is_err());
        assert!(js("while (true) {}").await.unwrap_err().to_string().contains("computed for more"));
        assert!(js("let a = []; while (true) a.push(new Array(1e6).fill(1))").await.is_err());
        // Waiting on a host call isn't CPU time.
        assert!(js("await srv.echo({ms: 900}); return 1").await.is_ok());
    }
}
