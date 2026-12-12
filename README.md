# AstroBox-NG-Module-PluginSystem

此项目为AstroBox插件模块，用于为astrobox提供插件功能，此库使用 AGPL 3.0 授权

This project is an AstroBox plugin module, used to provide plugin functionality for AstroBox. This library is licensed under AGPL 3.0.

## 插件 API Level 5

- [官方打包工具、Web IPC SDK、JavaScript／Python 示例](sdk/v5/README.md)
- [组件 WIT：`psys-world-v5`](wit/main.wit)
- [内置解释器版本、来源和校验值](runtime-assets/README.md)

v5 页面只读取插件包中的 `web_entry`，在无宿主权限的 iframe 中运行；页面只能通过专用 IPC 与本插件后端通信。v2/v3/v4 继续走原来的元素树和 WIT。组件后端可以携带自己的语言运行时；脚本后端通常直接用宿主内置解释器，不需要随包分发解释器。

## 额外条款 / Additional Terms
根据AGPL 3.0所述可选附加条款，本项目额外附加署名要求，使用此项目需在遵守AGPL 3.0条款后额外为此项目添加署名，署名包括但不限于本项目仓库地址，作者名等。

注: 附加条款以中文版为准，其他语言仅供参考！

According to the optional additional terms stated in AGPL 3.0, this project includes an additional attribution requirement. When using this project, after complying with the terms of AGPL 3.0, you must also add attribution for this project, which includes but is not limited to the project repository address, the author's name, etc.

Note: The additional terms are based on the Chinese version. Other languages are for reference only!