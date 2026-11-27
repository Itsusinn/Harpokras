# Harpokras

Harpokras 是一个 Rust 命令行工具，用于从 Git 提交中收集邮箱、替换身份信息，或抹除指定文字。输入可以是本地仓库、Git URL、GitHub 用户或组织。运行时需要系统 Git，远程传输沿用 Git 的凭据和 SSH 配置。

## 运行

```powershell
cargo install --path . --locked
harpokras seek --repo . --jsonl commits.jsonl
harpokras seek --repo . --csv identities.csv
harpokras seek --github-user alice
harpokras seek --github-user alice --include-pr-repos --csv identities.csv
harpokras seek --github-user alice --include-pr-repos --include-forks --csv-repos --csv identities-with-repos.csv
harpokras seek --github-org example
harpokras replace --repo . --match 'old@example.com' --to 'new@example.com' --output out
harpokras remove --github-org example --rules remove.toml --dry-run
```

`--github-user` 和 `--github-org` 按所有者枚举仓库，包含 fork 和归档仓库。设置环境变量 `GITHUB_TOKEN` 后可访问授权的私有仓库。令牌需要读取仓库元数据和内容的权限，推送还需要写入内容的权限。单仓失败会记录仓库名和原因，批处理结束后以非零状态退出。

`seek --github-user <账号> --include-pr-repos` 使用 `GITHUB_TOKEN` 分页读取该用户发起的 PR。已合并 PR 纳入目标仓库。开放或关闭但未合并的 PR 只纳入实际源仓库。源仓库已删除或不可见时，只扫描 GitHub 记录的 PR head 提交及其可达祖先，在 `repos` 中标为 `owner/repo@refs/pull/<编号>/head`。

`--include-forks` 递归枚举自有仓库和已合并 PR 目标仓库的可访问下游 fork。单凭未合并 PR 纳入的源仓库和 PR 分支不会触发 fork 扩展。此参数也适用于 `--github-org`。仓库按 GitHub ID 去重，各自按分支和标签确定可达历史。

启用 `--include-forks` 导出 CSV 或查看汇总时，harpokras 会合并分支与标签指向同一组提交的仓库，并在本次运行中跨仓库缓存提交对象的署名和父节点。即使 fork 各自新增了提交，共同祖先也只需解析一次。每个仓库从自己的分支和标签计算可达提交，`repos` 和邮箱计数保留各仓库的归属。逐提交 `--jsonl` 导出仍按仓库读取完整对象。

## seek

终端按原样出现的邮箱统计仓库数和提交数，大小写有别。同一邮箱在一条提交中出现多次计为一次。扫描范围为分支、标签以及本地远程跟踪分支和当前 HEAD 可达的提交。浅克隆只扫描已有历史，并在标准错误输出中提示。

`--jsonl` 写入新文件，每行包含 `repository`、`commit`、`author`、`committer`、`message` 和 `emails`。身份记录包含 Git 原始姓名、邮箱、Unix 秒数和时区，绕过 mailmap。正文位置以 1 为起点，`line` 表示行号，`column` 表示 UTF-8 或原始编码的字节列。正文识别常见的邮箱写法，包括提交末尾的协作者署名。遇到非 UTF-8 字节时，记录另含 `raw_commit_base64`，可还原原始对象内容。

`--csv identities.csv` 新建 UTF-8 文件，表头为 `name,email`。姓名和邮箱取自同一条作者、提交者记录，或提交说明中形如 `Co-authored-by: 姓名 <邮箱>` 的署名行（支持 `*-by`、`Cc`、`From`，字段名大小写均可）。只收录姓名和邮箱齐全的组合，按原始大小写跨提交和仓库去重，再按姓名和邮箱排序。可与 `--jsonl` 同时使用。

`--csv-repos` 会给 CSV 增加 `repos` 列。每行仍对应一个唯一的姓名和邮箱组合，新列是排序后的 JSON 字符串数组。GitHub 仓库用 `owner/repo` 标识。表格软件导入 CSV 时，将列类型设为文本可以保留以 `=` 开头的原始署名。

## replace 与 remove

`--match` 是区分大小写的字面值，`--regex` 使用 Rust regex 语法。身份字段要求整值匹配，正文替换所有命中片段。正则替换支持 `$1`、`${name}` 等捕获组。可重复指定 `--field`，取值为 `author-name`、`author-email`、`committer-name`、`committer-email`、`message`。省略时处理这五个字段。

`--rules` 接受 TOML 数组，后一条规则读取前一条的处理结果。以下为可传给 `replace` 的规则文件。

```toml
[[rule]]
regex = '([^@]+)@old\.example'
to = '${1}@new.example'
field = ['author-email', 'committer-email']

[[rule]]
match = 'old@example.com'
to = 'new@example.com'
field = ['message']
```

`remove` 使用相同的规则格式，省略 `to`。姓名写为 `Redacted`，邮箱写为 `redacted@example.invalid`，正文删除命中的部分。下面的 `remove.toml` 只处理指定邮箱，作者与提交者的姓名会保留。

```toml
[[rule]]
match = 'old@example.com'
field = ['author-email', 'committer-email', 'message']
```

## 改写结果与推送

`--dry-run` 打印直接匹配数、仅因父节点变化而重建的提交数、引用的旧新 ID 和移除的签名数。实际改写要求 `--output`，每个仓库生成一个经 `git fsck --full` 校验的独立 bare 仓库，例如 `out/project.git`。已有目标目录会报错。浅克隆须先补全历史再改写。

改写保留文件树、父节点顺序和时间戳，并更新指向新历史的标签。改写对象上失效的提交签名和标签签名会移除。改写范围是提交身份与说明，文件内容、标签说明、标签作者、其他克隆以及托管平台保留的历史都在这个范围之外。

```powershell
harpokras seek --repo out/project.git
harpokras replace --repo . --match 'old@example.com' --to 'new@example.com' --output publish --push --ref refs/heads/main --ref refs/tags/v1
```

`--push` 推送有变化的分支与标签，可用多个 `--ref` 进一步选择。对于本地输入使用 `origin` 的推送地址，对于 Git URL 和 GitHub 输入使用来源地址。每个仓库的引用更新作为一次原子推送，并以快照中的原始 ID 作为 lease。远端引用发生冲突、分支受保护或服务器不支持原子推送时，命令报告失败，本地产物仍可检查。
