<!-- 感谢贡献！请保留各个标题，未涉及的部分写「无」；「基线版本」必须填写。 -->

## 基线版本

<!-- 必填：PR 分支从哪个提交分出。评审据此判断能否三方合并、是否需要先同步 main。 -->
- 基线提交：`<不少于 12 位的提交 SHA，例如 d522cab48fa6>`
- 基线版本：`<该提交对应的 Sepia 版本，例如 0.3.11>`
- 落后 `main` 的提交数：`<整数，已同步则为 0>`

<details>
<summary>如何查看基线版本</summary>

在仓库根目录执行，把输出填到上面：

```sh
git fetch origin
git merge-base origin/main HEAD                         # 基线提交
git show $(git merge-base origin/main HEAD):backend/Cargo.toml | grep -m1 '^version'   # 基线版本
git rev-list --count $(git merge-base origin/main HEAD)..origin/main                  # 落后 main 的提交数
```

</details>

## 关联 issue

<!-- 填写 `Closes #编号` 或 `Fixes #编号`；没有对应 issue 时写「无」并说明原因。 -->

## 改动说明

<!-- 做了什么、为什么这样做；涉及取舍时说明放弃了哪些方案。 -->

## 类型

<!-- 保留适用的一项。 -->

- [ ] 缺陷修复
- [ ] 新功能
- [ ] 性能优化
- [ ] 重构（不改变行为）
- [ ] 文档 / 构建配置
- [ ] 其他：

## 验证方式

<!-- 实际运行过的命令或操作步骤及其结果，例如 `cargo test --test xxx`、`npm run typecheck --prefix frontend`、浏览器里核对的页面。
     没有运行过的检查请不要写成已验证。 -->

## 影响范围

- [ ] 仅改动本 PR 涉及的模块，不影响其他功能
- [ ] 改动了公开接口（HTTP / MCP / 插件 ABI）的返回或行为，已在改动说明中写明
- [ ] 改动了数据库结构，三种数据库（SQLite / PostgreSQL / MySQL）的迁移已同步
- [ ] 改动了用户可见的界面或文案

## 提交前确认

- [ ] 提交信息说明了实际改动内容
- [ ] 已在上方填写基线提交、基线版本与落后提交数
- [ ] 分支没有合并冲突；基线落后 `main` 较多时，已合并最新 `main` 并重新验证
- [ ] 代码与日志中不包含任何密钥、Token 或其他敏感信息
- [ ] 没有提交个人配置、缓存或构建产物
