# LaterKey 待办（ROADMAP）

按优先级排序。已完成的见 git 历史与 README。

## P0 · 收尾验证

- [ ] **Dock 再点最小化**实测（9 项需求里最后一项未真机验证）。
- [x] **Win+D 显示桌面**（2026-12-01 用户真机验收通过：多次按显/恢复均正常）。
- [ ] **Ctrl+Alt+A 系统截图**真机验收（2026-12-01 实现：物理 Ctrl+Alt+A → System Events 注入 ⇧⌘4 选区截图；单测与同通道组合键已验证，等用户按一次真实按键确认）。

> 2026-11-30 清账：辅助功能授权已完成（LaunchAgent `io.github.crazykun.laterkey` 常驻运行中）；
> Karabiner 功能层已卸载干净（服务进程与 DriverKit 扩展均无，不再改写事件），仅剩
> `/Library/Application Support/org.pqrs` 目录残留（要 sudo 删，不删也不影响）。历史配置备份在
> `~/.config/karabiner/karabiner.json.bak-laterkey-*` 与 `/tmp/karabiner-backup-before-uninstall-*.json`。

## P1 · 快捷键速览 + 物理键映射对照（已随 v0.2.0 发布，剩余为打磨项）

- [ ] **口径选择跨会话记忆**：速览顶部「物理键 / Mac 原生」切换目前每次打开回到物理键口径。
- [ ] **系统快捷键覆盖面**：只列内置表（symbolichotkeys）认识的 id，未知 id 不显示（宁缺勿错）。

> 部署注意（本机实测）：
> ① `package-macos.sh --install` 的 bootout 可能把旧实例变成**孤儿进程**（launchd 不再管理但进程
> 存活，仍持有实例锁）→ 新实例启动即干净退出、`KeepAlive SuccessfulExit=false` 不重启，表现为
> 「装完没生效」。处理：`kill` 孤儿 + `launchctl kickstart -k gui/$(id -u)/io.github.crazykun.laterkey`。
> ②（2026-11-30）本机打包**必须带 `LATERKEY_SIGN_IDENTITY=LaterKey`**：不设则 adhoc 签名，覆盖
> /Applications 后辅助功能授权（绑定证书身份）失效，启动即退。CI 走 secrets 无此问题。
> ③（2026-11-30）launchd job 存活期间替换 app 二进制后，后续 spawn 会一直 EX_CONFIG 失败，
> `kickstart -k` 无效，必须**完整 bootout + bootstrap** 才能恢复。
> ④（2026-11-30）本机 LaunchAgent 曾是最早期 `run --forever` 格式（CLI 模式：核心改键正常，但
> 托盘/面板/速览/剪贴板全不在），升级不会重写已存在的 plist——用 `laterkey install` 重写为
> 托盘模式裸启动。

## P2 · 剪贴板历史（Win+V）

- [x] 落盘存储（2026-11-30）：`~/.config/laterkey/clipboard/` 下 `history.json`（文本 + 图片引用）
      与 `images/<id>.png|tiff`（图片按条目 id 独立成文件，id 不复用、写一次）。原子写（tmp+rename）、
      权限 0600、启动恢复（损坏/缺图降级不 panic）、2 秒防抖保存 + 退出兜底；面板清空当场删图并归零
      next_id，防止新条目撞旧图文件。
- [ ] **待真机验证**：重启后历史恢复、面板自动聚焦、贴回激活时序。

## P3 · 分发与体验

- [ ] 配置热加载（手改 config.toml 后自动生效；目前只有界面开关会热更新）。
- [ ] 终端组/浏览器组的应用列表设置界面（现在只能手改 config.toml）。

> 2026-11-30 清账：GitHub Actions release 工作流已上线并稳定运行（v0.1.5 起每次 tag 自动构建
> universal dmg + bump homebrew-ailater cask，需仓库配置 `secrets.AILATER_TAP_TOKEN`）。
