# [`cmd/pluginpkg/pluginpkg.rs`](pluginpkg.rs)

## 文件定位

本文件是 Rust 版 `pluginpkg` 命令的业务入口，负责 manifest 源码生成、Go workspace 解析和插件构建。

## 核心职责

1. `main` 初始化并解析 `--pkg-dir`、`--out-dir`、`--pgo-file` 和 `--next-gen`，然后组装 `OsFs`/`ProdRunner`/`SystemClock`。
2. `run_with` 验证必填参数、绝对化路径、读取并解析 manifest，注入 `buildTime`，并校验 manifest 名称与包目录名一致。
3. `CODE_TEMPLATE` 与 `execute_go_template` 把动态 manifest 映射为导出 `PluginManifest` 的 Go 源文件；实现只支持当前固定模板使用的字段访问、`if` 和 `range`。
4. `build_go_flags` 生成可选 PGO、`codes[,nextgen]` tags、plugin build mode、输出路径和包目录参数。`build_plugin` 根据当前 Go workspace 选择构建环境，再以插件包目录为工作目录启动编译。
5. 成功后打印输出插件路径和 manifest JSON，最后删除临时源文件；致命失败保留该文件，复制 Go `defer` 遇 `os.Exit` 不执行的行为。

## 主要符号

- `pub const CODE_TEMPLATE: &str`：固定 Go 代码模板，保留前导换行，根据 `kind` 生成具体 manifest 类型，选择性填充 `Validate`/`OnInit`/`OnShutdown`/`OnFlush`，并展开 `export` 扩展点。
- `thread_local! { PKG_DIR, OUT_DIR, PGO_FILE, NEXT_GEN }`：复制 Go 包级 flag 变量的当前线程状态。`init_flags` 重置默认值，`set_flags`/`get_flags` 在结构化 `Flags` 与线程局部状态间同步。
- `pub fn usage(log, argv0) -> !`：打印 Go flag 风格的用法与默认项，再通过 `fatal_exit` 终止。
- `pub fn decode_manifest_toml(text) -> Result<Map<...>>` 与 `toml_to_json`：将 TOML 根表递归转为 JSON 动态值；非表根值报 `manifest root must be a table`。
- `pub fn template_truthy(value) -> bool`：对齐 Go `text/template` 条件真值，缺失、null、false、空串、数字零、空数组和空对象均为假。
- `pub fn execute_code_template(manifest) -> Result<String>`：固定模板的公开渲染入口；内部 `execute_go_template`、`find_action_end`、`take_until_end`、`lookup_field`、`format_field` 实现有限 Go 模板语义。
- `assert_manifest_string`：从动态 manifest 中取字符串；缺失或类型不对时以仿 Go interface type assertion 的消息 panic。
- `write_generated_source` 与 `persist_partial_source`：分别写入完整生成物，以及模板失败前尽力保留部分生成物。
- `pub fn build_go_flags(...) -> (String, Vec<String>)`：纯参数组装边界，返回 `.so` 路径与完整 `go build` argv。
- `build_plugin` 创建独立临时目录，将 `plugin_build_env` 返回的环境传给 `go build`，并在返回前检查目录清理结果。
- `plugin_build_env` 探测 `GOWORK`、`GOMOD` 和 TiDB 模块目录，按需初始化临时 workspace。
- `pub fn run_with(...)`：打包管线的核心编排器，所有外部副作经 `Fs`/`Runner`/`Clock`/`Write` 注入。
- `pub fn encode_manifest_json(...) -> io::Result<()>`：以稳定键序编码 manifest，处理 Go 默认 HTML 转义、`SetIndent(" ", "\t")` 形式和 `Encode` 尾换行。
- `pub fn main()`：生产接线层，从进程环境取参数，处理 flag 错误，然后调用 `run_with`。

## 执行流程

1. `bin_main.rs::main` 调用 `astersql_cmd_pluginpkg::main`，`lib.rs::main` 再调用本文件 `main`。
2. `main` 先用 `init_flags` 清空线程局部 flag，通过 `stubs::args_from_env`/`try_parse_flags` 解析命令行；解析失败则打印消息并进入 `usage`。
3. `run_with` 把 `Flags` 写入再读出线程局部状态。`pkg_dir` 或 `out_dir` 为空时立即显示帮助；三个非空路径通过 `Fs::abs` 归一化。
4. 管线读取 `<pkg_dir>/manifest.toml`，用 `decode_manifest_toml` 生成动态 map，再用 `Clock::now_string` 覆盖/添加 `buildTime`。
5. `assert_manifest_string` 要求 `name` 和 `version` 是字符串；`name` 还必须等于 `Fs::base(pkg_dir)`。
6. 流程先以 `0700` 创建/清空 `<pkg_dir>/<base>.gen.go`，再渲染模板。渲染失败时尽力写回已积累的部分文本；成功时写入完整文本。
7. `build_plugin` 在 `pkg_dir` 中以 `GO111MODULE=on` 探测 `go env GOWORK`。有活跃 workspace 时沿用该环境。
8. 未启用 workspace 时读取 `go env GOMOD`，并通过 `go list -m -f '{{.Dir}}' github.com/pingcap/tidb` 定位 TiDB。若查询成功但目录为空，先下载 TiDB 模块，再查询一次。
9. `go work init` 将插件模块和 TiDB 模块都加入临时 workspace。同一模块目录只传一次。TiDB 作为 workspace 主模块时，其 `go.mod` 中的 `replace` 会参与插件构建。
10. `Runner::run` 使用相同环境执行 `go build [-pgo=...] -tags=codes[,nextgen] -buildmode=plugin -o <out>/<name>-<version>.so <pkg_dir>`。
11. workspace 初始化或编译结束后，`build_plugin` 清理临时工作区。清理失败时写入命令日志，随后返回原始的初始化或编译结果。
12. 编译成功后，标准输出先打印成功提示，后由 `encode_manifest_json` 打印 manifest。JSON 编码失败只记录日志，不把已成功的插件构建改判为失败。
13. 最后尝试删除 `.gen.go`；删除失败只记录人工清理提示。

## 数据与状态

持久输入是 `manifest.toml`，在内存中表示为 `serde_json::Map<String, JsonValue>`。该 map 既是 Go 模板的数据源，也是成功输出的 JSON 数据源；`buildTime` 在运行时写入，因此会同时出现于生成 Go 代码和最终 manifest 输出中。源 TOML 没有静态 schema，必需字段主要由模板访问与 `name`/`version` 类型断言间接约束。

进程参数的规范表示是 `stubs::Flags`，本文件另用四个 thread-local cell 模拟 Go 包变量。它们不在线程间共享；`run_with` 每次会用传入值覆盖当前线程状态，而生产 `main` 会先重置。

文件系统上的中间状态是位于插件源目录的 `.gen.go`。它在调用 Go 工具链前创建，正常返回时删除，致命失败时保留作为诊断产物。输出 `.so` 名称由 `<name>-<version>.so` 确定；本文件不保存输出文件句柄，所有权属于 `go build`。

临时 `go.work` 位于系统临时目录。它只通过子进程的 `GOWORK` 生效。正常打包保持已有的 `go.mod`、`go.sum` 和 `go.work` 内容，Go 模块下载仍使用调用方配置的模块缓存。

## 依赖与调用关系

上游调用链是 `cmd/pluginpkg/bin_main.rs::main -> cmd/pluginpkg/lib.rs::main -> pluginpkg.rs::main -> run_with`。测试则直接调用 `run_with`、`execute_code_template`、`decode_manifest_toml`、`build_go_flags`、`template_truthy` 和 `encode_manifest_json`，用于分离验证编排与纯转换逻辑。

下游边界为：

- `toml::from_str -> toml_to_json`：解码并转换 manifest。
- `Fs::{abs,join,base,read_to_string,write,remove}`：路径、manifest 读取、临时文件写入与清理。生产实现是 `stubs.rs::OsFs`。
- `Clock::now_string`：产生 `buildTime`；生产实现是 `SystemClock`，测试用 `FixedClock`。
- `Runner::output` 捕获 Go 探测命令的 stdout 并继承 stderr。`Runner::run` 将编译器的 stdout 和 stderr 传到调用进程。两个入口都通过 `ProdRunner` 继承并覆盖子进程环境，测试使用 `ScriptedRunner` 记录调用。
- `tempfile::Builder` 分配唯一临时目录，`TempDir::close` 返回显式清理结果。工作区已被移除时视为清理成功，替代工作区目录的普通文件也会被删除。
- `serde_json::Serializer`：生成最终 manifest JSON；`BTreeMap` 先稳定键序，再重写缩进和 HTML 字符。
- Go 工具链在运行时提供 workspace 探测、模块下载、workspace 初始化及插件编译。

## 错误处理与边界

错误分为三类。第一类是用法/路径/读取/解析/生成/编译等致命错误：先向 `log` 写入 Go 对应文案，再调用 `fatal_exit`。`fatal_exit` 在生产构建中是进程退出码 1，在 `cfg(test)` 中是可被 `catch_unwind` 捕获的 panic。flag 语法错误由 `try_parse_flags` 返回消息后进入 `usage`。

插件目录缺少 Go 模块时，构建报 `plugin package ... must belong to a Go module`。探测、下载或初始化失败时，错误会带上相应的 Go 命令，并通过现有编译失败路径返回。

第二类是故意对齐 Go 非受控 panic 的动态类型错误：`name` 或 `version` 不是字符串时，`assert_manifest_string` 模拟 `manifest[...].(string)` 的 interface conversion panic，不会改写为名称不匹配等受控日志。

第三类是非致命收尾错误。临时工作区清理失败时记录 `remove temporary plugin workspace failure` 和底层错误信息，保留构建的返回状态。manifest JSON 编码失败和成功路径的 `.gen.go` 删除失败也只记录日志，保留已成功生成的 `.so`。

模板边界必须特别注意：它不是完整 Go `text/template` 实现。未支持的 action、未闭合 action/控制块、对字符串等不可迭代值执行 `range`、以及 range 项不能提供字段都会返回错误。range 内的 `.` 只绑定当前项，缺失字段产生 `<no value>` 而不回退到根 manifest。

## 并发与资源生命周期

`run_with` 顺序等待各个 Go 命令。每次构建拥有独立临时目录，`build_plugin` 返回时在成功和错误两种情况下都尝试删除。临时目录清理先于外层 `fatal_exit`。

flag 状态是 thread-local 而非全局锁保护状态，因此不会在并发线程间传播。可测边界使用 `&dyn Fs`/`&dyn Runner`/`&dyn Clock` 和可变 `Write` 借用，所有权在调用期内都留在上游。实现没有承诺 `run_with` 可在同一目录并发执行：固定 `.gen.go` 文件名会让同目录的并发打包互相截断或删除中间文件，扩展时不应假定它具备并发安全性。

`.gen.go` 生命周期复制 Go 的 `OpenFile + defer Remove + os.Exit`：先以截断模式创建，再逐步生成；正常返回时在所有输出完成后删除，任一后续致命退出均保留它。`pluginpkg_test.rs::deferred_remove_runs_after_manifest_output` 证明临时文件在 manifest 输出时仍存在；`parity_test.rs::contract_resource_cleanup` 证明构建失败保留、成功删除及删除失败仅记日志。

## 与 Go 版本的对应关系

Rust 版与 Go 版的实现形式差异主要是：

- Go 直接使用 `os`/`exec`/`time`/`flag`；Rust 通过 `Fs`/`Runner`/`Clock`/`Flags` 注入，生产实现放在 `stubs.rs`。
- Go 使用 BurntSushi TOML 解码到 `map[string]any`；Rust 使用 `toml::Value` 再转 `serde_json::Value`。
- Go 使用完整 `text/template`；Rust 只解释固定模板已用的语法子集，因此修改 `CODE_TEMPLATE` 时必须同步评估解释器。
- Go 的 `defer os.Remove` 是语言机制；Rust 显式在成功末尾删除，故意不用无条件 RAII 清理。
- Go map 的 JSON 键序不是本文件依赖的合同；Rust `encode_manifest_json` 为测试可重复性先用 `BTreeMap` 排序，同时仿真 Go HTML 转义、缩进和尾换行。

workspace 构建流程对应 Go 的 `buildPlugin` 和 `pluginBuildEnv`。提交 `ca7913d61159ca2f74c1762e0175dfecfdb15569` 为 `os.RemoveAll` 增加失败日志，Rust 由 `build_plugin` 在返回原始结果前记录。独立的 `pluginpkg_test.rs` 验证工作区清理和日志，并使用 Go 编译、加载插件，复现了 Go `TestBuildPluginWithTiDBReplacements` 的 classic、nextgen 和已有 workspace 场景。`parity_test.rs` 继续检查打包入口、构建参数和生成文件生命周期。

## 扩展指南

- 新增 CLI 参数时，同步更新 `stubs.rs::Flags`、`try_parse_flags`、本文件 thread-local 状态、`init_flags`/`set_flags`/`get_flags`/`usage`、生产 `main` 接线及 `parity_test.rs` 的 flag 语法测试。参数名、默认值、解析停止位置与布尔字面量都属于 Go 兼容面。
- 新增 manifest 字段或回调时，先修改 Go `codeTemplate` 与 Rust `CODE_TEMPLATE`，再确认 `execute_go_template` 已支持所用语法，并在 `parity_test.rs::contract_boundary_flags_and_template` 添加缺失、空值和正常值回归。不应把完整 Go 模板语法视为已支持。
- 改变 `go build` 参数、tags、PGO 或产物命名时，优先改 `build_go_flags`，然后更新 `parity_test.rs::contract_normal_packaging` 和 `contract_boundary_flags_and_template`，按完整 argv 顺序断言。
- 改变错误处理或清理时，必须同时考察 `pluginpkg.go` 的 `os.Exit`/`defer` 相互作用，并更新 `pluginpkg_test.rs` 和 `parity_test.rs::contract_error_paths`/`contract_resource_cleanup`。无条件 scope guard 会改变失败后保留 `.gen.go` 的可观测行为。
- 改变 JSON 输出时，要同时验证键序、Go HTML 转义、缩进前缀和尾换行；相关独立测试为 `manifest_json_uses_go_default_html_escaping` 以及 `contract_resource_cleanup` 尾部的 JSON 断言。
- 如需支持并发打包同一插件目录，必须先解决固定 `.gen.go` 文件名的冲突，并评估这是否仍符合 Go 工具对外契约；当前实现不提供这项保证。
- Rust 测试必须继续放在独立 `pluginpkg_test.rs`/`parity_test.rs` 中，不内嵌到生产文件。若改动模板或打包契约，同时与 `pluginpkg.go` 对照，不为了使测试通过而简化 Go 语义。
