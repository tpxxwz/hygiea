//! 后台运行和停（feature `app-daemon`）的端到端测试：真的起一个后台应用，再用 `daemon::stop` 停掉它，
//! 确认走的是正常关闭（组件的 `stop` 跑了、pid 文件删了），不是被强制结束。
//!
//! 测试二进制自己当四种进程，按环境变量分：
//! - 测试进程：用 `Command::output()` 起中转进程，读它的输出，确认中转进程一退出 `output()` 就返回
//!   （后台应用没有拿着测试进程的管道）；再用 `daemon::stop` 停掉后台应用
//! - 中转进程（[`RELAY_DIR`]）：用 `Command::status()` 起启动进程，输入输出直接给它（继承）。
//!   调用方的管道隔了一层进程才到 `spawn_detached`，和「`restart` 再起一个 `run -d`」这类用法一样
//! - 启动进程（[`LAUNCHER_DIR`]）：用 `spawn_detached` 按同样的命令行再起一个自己当后台应用，打出它的进程号后退出
//! - 后台应用（[`CHILD_DIR`]）：起一个 `Registry`
//!
//! 这个文件只能有这一个测试：子进程按父进程的命令行跑，不带过滤时会把文件里的测试都跑一遍。
//!
//! 运行：`cargo nextest run -p hygiea-core --all-features --test app_daemon`

#![cfg(feature = "app-daemon")]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use hygiea_core::Result;
use hygiea_core::app::{
    CancellationToken, ImmediateComponent, Name, Registry, RegistryConfig, Resources, component, daemon,
};
use tokio::task::JoinHandle;

/// 后台应用用的目录：pid 文件、组件停的时候写的标记文件都在这里
const CHILD_DIR: &str = "HYGIEA_TEST_DAEMON_CHILD_DIR";
/// 启动进程：值是后台应用用的目录
const LAUNCHER_DIR: &str = "HYGIEA_TEST_DAEMON_LAUNCHER_DIR";
/// 中转进程：值是后台应用用的目录
const RELAY_DIR: &str = "HYGIEA_TEST_DAEMON_RELAY_DIR";

/// 停的时候写一个标记文件：文件在就说明 `stop` 跑过，是正常关闭
struct MarkStopComponent {
    marker: PathBuf,
}

#[component]
impl ImmediateComponent for MarkStopComponent {
    type Config = PathBuf;

    fn build(_name: Name, marker: Self::Config) -> Self {
        Self { marker }
    }

    async fn startup(
        &mut self,
        _state: &Resources,
        _shutdown: CancellationToken,
    ) -> Result<Option<JoinHandle<()>>> {
        Ok(None)
    }

    async fn stop(&mut self) -> Result<()> {
        std::fs::write(&self.marker, "stopped").expect("write stop marker");
        Ok(())
    }
}

#[tokio::test]
async fn stop_shuts_detached_app_down_gracefully() {
    if let Some(dir) = std::env::var_os(CHILD_DIR) {
        run_child_app(PathBuf::from(dir)).await;
        return;
    }
    if let Some(dir) = std::env::var_os(LAUNCHER_DIR) {
        launch(PathBuf::from(dir));
        return;
    }
    if let Some(dir) = std::env::var_os(RELAY_DIR) {
        relay(PathBuf::from(dir));
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("app.pid");
    let marker = dir.path().join("stopped");

    // 在别的线程里等 output()：后台应用拿着管道时它不返回，测试按超时失败，不一直挂着
    let mut relay = std::process::Command::new(std::env::current_exe().unwrap());
    relay.args(std::env::args_os().skip(1)).env(RELAY_DIR, dir.path());
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || sender.send(relay.output()));
    let output = receiver
        .recv_timeout(Duration::from_secs(30))
        .expect("relay's output() returns once it exits: the detached app must not hold the caller's pipes")
        .unwrap();
    assert!(output.status.success(), "relay: {}", String::from_utf8_lossy(&output.stderr));
    let pid: u32 = String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("pid ")?.trim().parse().ok())
        .unwrap_or_else(|| panic!("launcher printed no pid: {}", String::from_utf8_lossy(&output.stdout)));
    assert_eq!(daemon::status(&pid_file), Some(pid));
    assert!(!marker.exists());

    let started = Instant::now();
    assert_eq!(daemon::stop(&pid_file, Duration::from_secs(30)).unwrap(), Some(pid));
    assert!(marker.exists(), "component stop ran: graceful shutdown, not killed");
    assert!(!pid_file.exists(), "pid file removed on exit");
    assert_eq!(daemon::status(&pid_file), None);
    // 正常关闭没有要等的组件，很快就结束
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
}

/// 中转进程：起启动进程，输入输出给它（继承），等它结束
fn relay(dir: PathBuf) {
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(std::env::args_os().skip(1))
        .env(LAUNCHER_DIR, dir)
        .status()
        .unwrap();
    assert!(status.success(), "launcher: {status}");
}

/// 启动进程：用 `spawn_detached` 起后台应用，打出它的进程号。后台应用继承环境变量，看到 [`CHILD_DIR`] 就当后台应用跑
fn launch(dir: PathBuf) {
    // 启动进程只有这一个线程在读写环境变量
    unsafe { std::env::set_var(CHILD_DIR, &dir) };
    let pid = daemon::spawn_detached(&dir.join("app.pid"), Duration::from_millis(500), Duration::from_secs(30)).unwrap();
    println!("pid {pid}");
}

/// 后台应用：带 pid 文件和 [`MarkStopComponent`] 跑一个应用，直到被 `daemon::stop` 停掉
async fn run_child_app(dir: PathBuf) {
    let config = RegistryConfig {
        pid_file: Some(dir.join("app.pid").display().to_string()),
        ..Default::default()
    };
    let (result, _log_guard) = Registry::with_config(config)
        .add::<MarkStopComponent>(dir.join("stopped"))
        .run()
        .await;
    result.unwrap();
}
