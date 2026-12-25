# Changelog

## [0.8.0](https://github.com/ryoshin0830/lolipoper/compare/v0.7.2...v0.8.0) (2026-12-25)


### Features

* **providers:** mark providers the key cannot use as unavailable ([7bb5413](https://github.com/ryoshin0830/lolipoper/commit/7bb5413c461bf5b8edacb254642bf404a0fc29ec))
* **providers:** mark providers the key cannot use as unavailable ([fb500b2](https://github.com/ryoshin0830/lolipoper/commit/fb500b2be7771e9653128803afd7b12ffdfe2bd8)), closes [#37](https://github.com/ryoshin0830/lolipoper/issues/37)


### Bug Fixes

* **providers:** keep access marks and pins in step ([9db3cd8](https://github.com/ryoshin0830/lolipoper/commit/9db3cd8ac7f240b126021c39891dd176889d61af)), closes [#37](https://github.com/ryoshin0830/lolipoper/issues/37)

## [0.7.2](https://github.com/ryoshin0830/lolipoper/compare/v0.7.1...v0.7.2) (2026-12-24)


### Bug Fixes

* **providers:** clear stored excluded pins and repair harness files ([b62a9de](https://github.com/ryoshin0830/lolipoper/commit/b62a9de2f796ef8bc0ae19e9eddf22c9a8a94bf1))
* **providers:** stop offering gateway providers that reject pins ([e35b708](https://github.com/ryoshin0830/lolipoper/commit/e35b708a0f9d31f70500763d65e3ccf04b8b9ee3))
* **providers:** stop offering gateway providers that reject pins ([b67f9a2](https://github.com/ryoshin0830/lolipoper/commit/b67f9a29ec00909bc41b684b2b8fce9390993cf2))

## [0.7.1](https://github.com/ryoshin0830/lolipoper/compare/v0.7.0...v0.7.1) (2026-12-24)


### Bug Fixes

* **sidebar:** keep the lolipoper panel in every tab and workspace ([#33](https://github.com/ryoshin0830/lolipoper/issues/33)) ([ca4437b](https://github.com/ryoshin0830/lolipoper/commit/ca4437b8060b3fa56645a976d528a0d0804536dd))

## [0.7.0](https://github.com/ryoshin0830/lolipoper/compare/v0.6.1...v0.7.0) (2026-12-23)


### Features

* **panel:** refresh models and status without restarting lolipoper ([#31](https://github.com/ryoshin0830/lolipoper/issues/31)) ([33e8598](https://github.com/ryoshin0830/lolipoper/commit/33e85988ab0ab2bff2109f9144383765c6da7b25))

## [0.6.1](https://github.com/ryoshin0830/lolipoper/compare/v0.6.0...v0.6.1) (2026-12-22)


### Bug Fixes

* **codex:** stop sending verbosity to models that don't take it ([#28](https://github.com/ryoshin0830/lolipoper/issues/28)) ([af5e15f](https://github.com/ryoshin0830/lolipoper/commit/af5e15f0d63f8a4d27142144806d8b7f3b3d9ae4))

## [0.6.0](https://github.com/ryoshin0830/lolipoper/compare/v0.5.0...v0.6.0) (2026-12-18)


### Features

* **models:** pick which gateway provider serves the active model ([#24](https://github.com/ryoshin0830/lolipoper/issues/24)) ([d78f4d0](https://github.com/ryoshin0830/lolipoper/commit/d78f4d0f9cd69e64ddd6633626402dbab31c586c))

## [0.5.0](https://github.com/ryoshin0830/lolipoper/compare/v0.4.1...v0.5.0) (2026-12-17)


### Features

* **dsh:** route DeepSeek Harness (dsh) through the gateway ([#21](https://github.com/ryoshin0830/lolipoper/issues/21)) ([ef59d6a](https://github.com/ryoshin0830/lolipoper/commit/ef59d6a8c72dab3575117586edb3c2c63eb03a3b)), closes [#19](https://github.com/ryoshin0830/lolipoper/issues/19)

## [0.4.1](https://github.com/ryoshin0830/lolipoper/compare/v0.4.0...v0.4.1) (2026-12-17)


### Bug Fixes

* **ui:** drop operator-affiliation wording from launcher header ([#18](https://github.com/ryoshin0830/lolipoper/issues/18)) ([57aabb8](https://github.com/ryoshin0830/lolipoper/commit/57aabb8c7b86a3a2e7b2acc3b502141d34e6f07a))

## [0.4.0](https://github.com/ryoshin0830/lolipoper/compare/v0.3.0...v0.4.0) (2026-12-11)


### Features

* **mgmt:** add console browser opener, optional management token, and direct API key issuance ([#15](https://github.com/ryoshin0830/lolipoper/issues/15)) ([b941934](https://github.com/ryoshin0830/lolipoper/commit/b941934c6e698e43e0d5a0ddb136172357a5dd80))

## [0.3.0](https://github.com/ryoshin0830/lolipoper/compare/v0.2.1...v0.3.0) (2026-12-10)


### Features

* **ux:** add guide hub, pane recovery, safe full quit, and home default cwd ([#13](https://github.com/ryoshin0830/lolipoper/issues/13)) ([11f956c](https://github.com/ryoshin0830/lolipoper/commit/11f956ce198cfd79b7c6c6213a0b2f5300f729fe))


### Bug Fixes

* **codex:** generate local model_catalog_json to silence /models refresh errors ([#12](https://github.com/ryoshin0830/lolipoper/issues/12)) ([4905d2c](https://github.com/ryoshin0830/lolipoper/commit/4905d2c0ef4dc1d70b43e79139570e6066ea4952))

## [0.2.1](https://github.com/ryoshin0830/lolipoper/compare/v0.2.0...v0.2.1) (2026-12-10)


### Bug Fixes

* **ci:** pass the npm tarball as a ./ path so npm does not read it as a GitHub repo ([#10](https://github.com/ryoshin0830/lolipoper/issues/10)) ([a122be4](https://github.com/ryoshin0830/lolipoper/commit/a122be4126dd095b83893d98389f599a818d5e92))

## [0.2.0](https://github.com/ryoshin0830/lolipoper/compare/v0.1.1...v0.2.0) (2026-12-10)


### Features

* single-screen launcher TUI, herdr Gateway/Models panels, and batch model switch ([#6](https://github.com/ryoshin0830/lolipoper/issues/6)) ([a7fa741](https://github.com/ryoshin0830/lolipoper/commit/a7fa741bc8772e3efdfcd2ee29c1fb150792f299))
* **ui:** UI v2 with single model, Light/Dark theme, unified sidebar, and harness auto-resume ([#9](https://github.com/ryoshin0830/lolipoper/issues/9)) ([e6ffae8](https://github.com/ryoshin0830/lolipoper/commit/e6ffae877924c0816d6f8cf4f261d0fe7922e8f6))


### Bug Fixes

* **security:** harden key storage, shell hooks, shims, and TLS verification ([#8](https://github.com/ryoshin0830/lolipoper/issues/8)) ([6aa4b3a](https://github.com/ryoshin0830/lolipoper/commit/6aa4b3a2cb5ff86b14839db0e254764901314c35))

## [0.1.1](https://github.com/ryoshin0830/lolipoper/compare/lolipoper-v0.1.0...lolipoper-v0.1.1) (2026-12-10)


### Bug Fixes

* **ci:** grant id-token: write to the npm publish job ([#2](https://github.com/ryoshin0830/lolipoper/issues/2)) ([1fa1175](https://github.com/ryoshin0830/lolipoper/commit/1fa1175d3095b4b604c846ac6ea20fd151c06cb3))

## 0.1.0 (2026-12-10)


### Features

* start herdr with shims for claude, codex and pi ([561b6e8](https://github.com/ryoshin0830/lolipoper/commit/561b6e807140ba9ab50185e8312b325c91b7e209))


### Bug Fixes

* keep the lolipoper herdr session out of ~/.config/herdr ([a4aa99a](https://github.com/ryoshin0830/lolipoper/commit/a4aa99ac645752657dbb36b28d77038d33db5596))
* make claude, codex and pi work against the real gateway ([b563d9a](https://github.com/ryoshin0830/lolipoper/commit/b563d9a3cd374755fc16caaf7e4baf7c43e8ec99))
