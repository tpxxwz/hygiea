# app：Registry、组件、Resources

hygiea 应用框架的核心：程序按"组件"组织，Registry 负责读配置、按依赖排序启动组件、
等退出信号、按顺序关闭。具体组件（db、redis、http、grpc ……）怎么实现不在这里，
这里只讲它们都要遵守的那套机制在内部怎么实现、为什么这样设计。

怎么用（配置从哪来、两阶段启动、组件依赖、优雅关闭）见 `hygiea-core/src/app/mod.rs` 的模块文档（docs.rs 上是 `hygiea::app`），
各类型、方法的行为（重复插入会 panic、回调只能设一次、超时会 abort……）在它们自己的文档。代码在 `hygiea-core/src/app/`，`#[component]` 宏在 `hygiea-macros/src/component.rs`。

---

## 1. 几个概念

| 概念 | 是什么 | 谁建、谁用 |
|---|---|---|
| `Registry` | 组件注册表，整个应用的启动入口 | `main` 里 `load_config` 建出来，`add` 组件，`run().await` |
| `RegistryConfig` | 框架自己的配置：`app_name`、日志、关闭超时 | 放在应用配置的 `[registry]` 下；`Resources` 持有一份给组件读 |
| `Component` | 一个可启动、可关闭的单元（连接池、HTTP 服务……） | 组件作者实现；Registry 调用 |
| `Immediate` / `Deferred` | 组件的两种启动方式 | `Component::Kind`，`#[component]` 宏自动填 |
| `Resources` | 组件之间共享资源的容器，按"类型 + 名字"存取；另外带着 `RegistryConfig` | Registry 持有一份；组件往里放、从里取 |
| `ResourceSink` / `ReadyResources` | `Resources` 的阶段视图：只能放 / 只能读 | Deferred 组件的两个阶段拿到的参数 |
| `ResourceId` | "类型 + 名字"，声明 `provides` / `depends_on` 用 | 组件作者声明；Registry 排序、校验 |
| `ConfigResource` | "一份配置建一个资源"的资源 trait | 连接池类资源实现 |
| `ImmediateResourceComponent<R>` | 给 `ConfigResource` 套上的通用 Immediate 组件 | 连接池类组件直接用它，不用手写组件 |

---

## 2. 整体流程

```mermaid
flowchart TD
    A["Registry::load_config(&ConfigArgs)"] --> A1["合并配置：env 文件 → -f 文件 → 环境变量 → --set"]
    A1 --> A2["反序列化成应用配置 T，取出 RegistryConfig"]
    A2 --> A3["校验 app_name：snake_case，且 env 前缀 == app_name 大写"]
    A3 --> B["Registry::with_config：装日志，建 Resources（带上 RegistryConfig）"]
    B --> C["add / add_named：build 组件，记下 provides / depends_on"]
    C --> D["run()"]
    D --> D0["装信号监听"]
    D0 --> D1["按依赖排序（拓扑排序），缺依赖 / 成环 / 重复提供 → 直接报错"]
    D1 --> E["第一阶段：按顺序 Immediate::startup / Deferred::prepare，检查 provides 都放进去了"]
    E --> F["before_activate 回调"]
    F --> G["第二阶段：Deferred::activate"]
    G --> H["on_ready 回调"]
    H --> I["等退出信号，同时盯着各组件的后台任务"]
    I --> J["shutdown_delay → 先逆序关 Deferred，再逆序关 Immediate"]
```

任何一步失败（第一阶段、回调、第二阶段），已经启动的组件都会按关闭顺序关掉，`run` 返回错误。
运行中某个组件的后台任务自己结束了（panic 或提前退出），也当作失败：关掉所有组件，返回 `TaskExited`，
进程非 0 退出，交给 k8s / systemd 重启。

---

## 3. 配置和 app_name

配置来源和优先级、`app_name` 的格式和它与环境变量前缀的关系，见 `app/mod.rs` 和 `RegistryConfig::app_name` 的文档。设计上：

- `app_name` 是整个进程的身份，组件会拿它当 SQL 标识符（live config、锁表的表名前缀）、连接名（PG 的 `application_name`），
  所以格式限定成 `[a-z][a-z0-9_]*`，组件里不允许另外配置覆盖它
- 默认是 `hygiea`，和默认的环境变量前缀 `HYGIEA` 对得上，什么都不配也能启动
- 配置读不到、解析失败、校验不过时日志还没装，所以打到 stderr 后 panic（启动期错误）

配置合并的实现（`config.rs`）：

- 用 `config` crate 的 builder 按优先级叠加：环境配置文件、`-f` 的文件（`config::File`），环境变量（`config::Environment`，
  前缀和层级都用 `__` 分隔、`try_parsing` 把值识别成数字和布尔），`--set`（`set_override`），最后 `try_deserialize` 成应用配置 `T`
- 合并之前先建 `ConfigPlan`：记下这次的环境名和它从哪来、要读的文件、会参与合并的环境变量名、`--set` 的 key。
  启动时打到 stdout；任何一步失败（`apply --set`、`load`、`parse`、`validate`）都把它连同错误和原因链打到 stderr 再 panic。
  只记名字和 key、不记值，因为值里可能有密码

---

## 4. 组件

两种启动方式（Immediate / Deferred）和各阶段拿到什么见 `app/mod.rs`「组件和两阶段启动」。

- 分两阶段的目的是：**所有组件都准备好了，才有组件开始对外服务**。比如端口被占用这种错误在 `prepare` 里就会暴露，这时还没有任何服务在接请求
- 阶段视图让"在第一阶段读资源"编译不过（`ResourceSink` 没有 `get`），不用靠约定。
  宏的 UI 测试 `hygiea-macros/tests/component_ui/fail/prepare_reads_resources.rs` 守着这一条
- `provides` / `depends_on` 在 `add` 时就取出来存好，之后不再变

### `#[component]` 宏

组件作者只写一个 impl 块：

```rust
#[component]
impl ImmediateComponent for MyComponent {
    type Config = MyConfig;
    fn build(name: Name, config: MyConfig) -> Self { .. }
    fn provides(&self) -> Vec<ResourceId> { .. }
    async fn startup(&mut self, state: &Resources, shutdown: CancellationToken) -> Result<Option<JoinHandle<()>>> { .. }
}
```

宏把 `Config`、`build`、`provides`、`depends_on`、`stop`、`shutdown_timeout` 拆到 `impl Component` 里，
按 impl 的 trait 填好 `Kind`，两个 impl 都加上 `#[async_trait]`。
用在别的 trait 上、手写 `type Kind`、方法名写错，都会编译报错。

### 内部：类型擦除

Registry 要把不同类型的组件放进同一个 `Vec`。`Kind::wrap` 把组件包成 `Box<dyn ComponentObject>`，
它只有三个方法：`startup`（第一阶段）、`activate`（第二阶段）、`stop`。

- Immediate 的包装：`startup` 调 `ImmediateComponent::startup`，`activate` 什么都不做。
- Deferred 的包装：`startup` 调 `prepare(&ResourceSink::new(state))`，`activate` 调 `activate(ReadyResources::new(state), ..)`。

`Kind` 在私有模块 `sealed` 里，外部只能用 `Immediate` / `Deferred` 两种。

---

## 5. Resources 和依赖

### Resources

```rust
#[derive(Clone)]
pub struct Resources {
    registry_config: Arc<RegistryConfig>,
    map: Arc<DashMap<ResourceKey, Arc<dyn Any + Send + Sync>>>,
}
```

- 取出来的是克隆，所以资源本身应该是便宜克隆的句柄（内部 `Arc`）；`Resources` 本身克隆也很便宜，`ResourceSink` / `ReadyResources` 都只是包了一份

### provides / depends_on

组件声明自己提供哪些、依赖哪些 `ResourceId`，Registry 在 `run` 一开始就排好第一阶段的启动顺序：

- Kahn 拓扑排序：依赖都已排好的组件里挑 `add` 最早的，所以没有依赖关系的组件保持 `add` 的顺序。
- Deferred 组件的依赖只在第二阶段读（那时第一阶段都完成了），所以只检查有没有组件提供，不参与排序
- 缺依赖、重复提供、成环在启动任何组件之前就报错，报错的种类见 `app/mod.rs`「组件依赖」

### 两个回调

时机和适合做什么见 `app/mod.rs`，示例见 `app_two_phase`。返回 `Err` 和组件启动失败一样处理。

---

## 6. RegistryConfig 和 ConfigResource

### 组件怎么拿到 RegistryConfig

`[registry]` 那段配置（应用名等）是进程级、启动前就确定的信息，不是组件产出的资源，所以不放进 map，
而是作为 `Resources` 的字段，建 `Resources` 时就给：

```rust
resources.registry_config().app_name      // Immediate::startup、两个回调
sink.registry_config().app_name           // Deferred::prepare：读不了资源，但能拿到它
ready.registry_config().app_name          // Deferred::activate
```

各阶段都能取，不用声明依赖：它从一开始就在。

### ConfigResource / ImmediateResourceComponent

Redis 连接池、HTTP 客户端这类组件做的事都一样：按配置建出资源、按组件名放进 Resources、关闭时关掉。差别只在怎么建、怎么关，
所以资源实现 `ConfigResource`，组件直接用通用的 `ImmediateResourceComponent<R>`：

```rust
#[async_trait]
impl ConfigResource for FredRedisPool {
    type Config = RedisConfig;
    async fn from_config(config: &RedisConfig, registry_config: &RegistryConfig) -> Result<Self> { .. }
    async fn close(&self) -> Result<()> { .. }
}
pub type RedisComponent = ImmediateResourceComponent<FredRedisPool>;
```

`ImmediateResourceComponent<R>` 做什么（按组件名提供、`startup` 建、`stop` 关）见它自己的文档。它没有 `depends_on`，
所以 `from_config` 里只用配置和 `RegistryConfig`，不读别的资源，参数里也就没有 `Resources`。

`from_config` 要第二个参数，是因为它不经过 Registry 也要能调（测试、脚本），这时没有 `Resources`；
而有的资源在建的时候就要用应用名（PG 连接的 `application_name`、live config 的表前缀）。

不经过 Registry：`FredRedisPool::from_config(&config, &RegistryConfig::default())`，应用名是默认的 `hygiea`，和经过 Registry 不配时一样。

一个配置建多个资源、要跑后台任务、Deferred 组件，照常手写组件。数据库组件就是一个配置按 `uses` 建多个资源（业务池、
`DbLiveConfig`、`DbLockClient`）：6 种连接池共用一个手写的泛型组件 `DbComponent<C>`，不经过 Registry 用 `DbResources::from_config`
一次建出全部，规则一样（参数是配置和 `RegistryConfig`）。

---

## 7. 关闭

顺序、超时、k8s 的配置见 `Registry::run` 和 `app/mod.rs`「优雅关闭」。内部：

- 每个组件：触发它自己的 `CancellationToken` → 等它的后台任务结束 → 调 `stop`；单独计时，超时的 abort 任务，一个卡住的组件不会占掉后面组件的时间
- 信号监听在 `run` 一开始就装好：组件启动期间收到的信号会留着，启动完成后马上走优雅关闭，不会被系统默认行为直接杀掉
- 关闭途中再收到信号走 `signal.rs` 的 `force_exit`：`process::exit(130)`，不跑析构函数，文件日志缓冲里最后几行可能写不进去，
  所以这条同时打到 stderr

## 8. 后台运行和停（app-daemon）

用法见 `hygiea-core/src/app/daemon.rs` 的模块文档。Windows 上：

- 停：`Registry::run` 监听命名管道 `\\.\pipe\hygiea-stop-<进程号>`（`signal.rs` 的 `ShutdownSignals` 里和 Ctrl-C 一起等），
  `stop` 连上它就是让它正常关闭。管道建成第一个实例（`first_pipe_instance`），名字被占了就不监听
- 后台起：`CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB`，不允许脱离作业时去掉 `CREATE_BREAKAWAY_FROM_JOB` 再起
- 后台起直接调 `CreateProcessW`，`bInheritHandles` 传 `FALSE`，不用 std 的 `Command`：std 在 Windows 上起进程总是继承
  全部可继承的句柄，没有关掉的选项（`spawn_with_attributes` 还没稳定），process-wrap 也没有。只把标准输入输出的句柄设成不可继承不够：
  调用方经过一层进程（比如 `restart` 用 `Command::status()` 起 `run -d`）时，std 复制出来的是新句柄，最上面那个管道的原句柄
  照样被继承下来，后台进程拿着它，调用方的 `output()` 就一直等。命令行按 std 的引号规则拼（`command_line`）
