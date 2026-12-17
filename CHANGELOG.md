# Changelog

## [0.6.1](https://github.com/eatingDream-antigravity-plugins/colab-deck/compare/v0.6.0...v0.6.1) (2026-12-17)


### Bug Fixes

* **exec:** release code run lease before marking worker suspended ([#74](https://github.com/eatingDream-antigravity-plugins/colab-deck/issues/74)) ([5357223](https://github.com/eatingDream-antigravity-plugins/colab-deck/commit/5357223117ed40efbab6769c8bb424a78176cd6c))
* **mcp:** respect idle poll interval in keep_fresh_tick when panel is unvisited ([#76](https://github.com/eatingDream-antigravity-plugins/colab-deck/issues/76)) ([038289e](https://github.com/eatingDream-antigravity-plugins/colab-deck/commit/038289e848e2075fcab546dc78a4ba438f9b460f))

## [0.6.0](https://github.com/eatingDream-antigravity-plugins/colab-deck/compare/v0.5.0...v0.6.0) (2026-12-06)


### Features

* **code-exec:** durable ledger persistence, unconfirmed recovery, and stable PGID tracking ([#64](https://github.com/eatingDream-antigravity-plugins/colab-deck/issues/64)) ([f722fac](https://github.com/eatingDream-antigravity-plugins/colab-deck/commit/f722fac70cce1837122fd72a95853198a9d8fc18))
* **ctl:** enforce foreground execution, passive previews, in-process Drive consent, and pinned stop targets ([#65](https://github.com/eatingDream-antigravity-plugins/colab-deck/issues/65)) ([6212d02](https://github.com/eatingDream-antigravity-plugins/colab-deck/commit/6212d02742ca2eac67a5dfaa6348e254e78bbff2))
* **notebook-job:** decouple batch poll timeout, isolate run outputs, and couple heartbeat to progress ([#63](https://github.com/eatingDream-antigravity-plugins/colab-deck/issues/63)) ([2f904fc](https://github.com/eatingDream-antigravity-plugins/colab-deck/commit/2f904fcd9daa23de9088acdf2a78b88882d8b593))


### Bug Fixes

* harden security boundaries and fix confirmed CodeRabbit bugs ([#61](https://github.com/eatingDream-antigravity-plugins/colab-deck/issues/61)) ([f2d0de3](https://github.com/eatingDream-antigravity-plugins/colab-deck/commit/f2d0de30503e1e128b8186eda0d761f7cf88405c))

## [0.5.0](https://github.com/eatingDream-antigravity-plugins/colab-deck/compare/v0.4.5...v0.5.0) (2026-12-06)


### Features

* achieve ToS-compliant feature parity with colab-playground and simplify project-level attribution ([#59](https://github.com/eatingDream-antigravity-plugins/colab-deck/issues/59)) ([818b63f](https://github.com/eatingDream-antigravity-plugins/colab-deck/commit/818b63f34bab7a72abaa3d579544aee52771a8a7))

## [0.4.5](https://github.com/eatingDream-antigravity-plugins/colab-deck/compare/v0.4.4...v0.4.5) (2026-12-06)


### Bug Fixes

* **cli:** accept cached colab update hints and 0.8.1 notices in sessions parser ([#57](https://github.com/eatingDream-antigravity-plugins/colab-deck/issues/57)) ([a67f259](https://github.com/eatingDream-antigravity-plugins/colab-deck/commit/a67f259a2a9ad436030fdfeaa8cba49cffaaab85))

## [0.4.4](https://github.com/eatingDream-antigravity-plugins/colab-deck/compare/v0.4.3...v0.4.4) (2026-12-04)


### Documentation

* prune restated file map from AGENTS.md ([#55](https://github.com/eatingDream-antigravity-plugins/colab-deck/issues/55)) ([45d4bb1](https://github.com/eatingDream-antigravity-plugins/colab-deck/commit/45d4bb14d3664700f92282e61295fa0f01127023))

## [0.4.3](https://github.com/eatingDream-antigravity-plugins/colab-deck/compare/v0.4.2...v0.4.3) (2026-12-04)


### Performance Improvements

* **coordinator:** modularize runtime, add incremental snapshot projection, and harden invariants ([#53](https://github.com/eatingDream-antigravity-plugins/colab-deck/issues/53)) ([7c76d30](https://github.com/eatingDream-antigravity-plugins/colab-deck/commit/7c76d30b27b28ef143057bf70cb7a53fbd516246))

## [0.4.2](https://github.com/eatingDream-antigravity-plugins/colab-deck/compare/v0.4.1...v0.4.2) (2026-12-03)


### Bug Fixes

* **panel:** sync Panel Kit v0.5.1 (fa2377ac7ab4) ([#50](https://github.com/eatingDream-antigravity-plugins/colab-deck/issues/50)) ([e734f48](https://github.com/eatingDream-antigravity-plugins/colab-deck/commit/e734f48760121a989bd0e71ed43050e9a96d35b6))

## [0.4.1](https://github.com/eatingDream-antigravity-plugins/colab-deck/compare/v0.4.0...v0.4.1) (2026-11-30)


### Bug Fixes

* **panel:** enforce global maxInFlight=1 host RPC gate across act() and poller ([#46](https://github.com/eatingDream-antigravity-plugins/colab-deck/issues/46)) ([81b34c3](https://github.com/eatingDream-antigravity-plugins/colab-deck/commit/81b34c35f2d2697eaddd515cc6ddfb8038721846))

## [0.4.0](https://github.com/eatingDream-antigravity-plugins/colab-deck/compare/v0.3.12...v0.4.0) (2026-11-30)


### Features

* **panel:** extract shared mountColabView for Agy Deck embedding ([#44](https://github.com/eatingDream-antigravity-plugins/colab-deck/issues/44)) ([5b519d2](https://github.com/eatingDream-antigravity-plugins/colab-deck/commit/5b519d2b5ccd4eac2c961b083b05101ca070279b))

## [0.3.12](https://github.com/eatingDream-antigravity-plugins/colab-deck/compare/v0.3.11...v0.3.12) (2026-11-30)


### Bug Fixes

* remove non-essential checksum verification and sync kit v0.4.8 ([#41](https://github.com/eatingDream-antigravity-plugins/colab-deck/issues/41)) ([5802d47](https://github.com/eatingDream-antigravity-plugins/colab-deck/commit/5802d47a2c6dc5bf99f882f74a1db9a1cfddebc3))

## [0.3.11](https://github.com/eatingDream-antigravity-plugins/colab-deck/compare/v0.3.10...v0.3.11) (2026-11-30)


### Bug Fixes

* **kit:** sync agy-mcp-kit v0.4.7 inline auto-resize ([#39](https://github.com/eatingDream-antigravity-plugins/colab-deck/issues/39)) ([220fdd5](https://github.com/eatingDream-antigravity-plugins/colab-deck/commit/220fdd538184bb75d2e94cc743f5e1dbec984cd0))

## [0.3.10](https://github.com/eatingDream-antigravity-plugins/colab-deck/compare/v0.3.9...v0.3.10) (2026-11-30)


### Bug Fixes

* **panel:** enforce single-flight poll coalescing and harden install.sh symlink guards ([#37](https://github.com/eatingDream-antigravity-plugins/colab-deck/issues/37)) ([3a2560f](https://github.com/eatingDream-antigravity-plugins/colab-deck/commit/3a2560fbc264c61cd1121aab87d003427fb221a2))

## [0.3.9](https://github.com/eatingDream-antigravity-plugins/colab-deck/compare/v0.3.8...v0.3.9) (2026-11-30)


### Bug Fixes

* **tunnels:** preserve target-account tunnels on account switch ([#35](https://github.com/eatingDream-antigravity-plugins/colab-deck/issues/35)) ([76433a7](https://github.com/eatingDream-antigravity-plugins/colab-deck/commit/76433a7b836f83de754f1ae506461e96d76a7851))

## [0.3.8](https://github.com/eatingDream-antigravity-plugins/colab-deck/compare/v0.3.7...v0.3.8) (2026-11-30)


### Bug Fixes

* **panel,tests:** resolve colab-deck[#32](https://github.com/eatingDream-antigravity-plugins/colab-deck/issues/32) a11y, touch targets, warm-read parity, and kit sync ([#33](https://github.com/eatingDream-antigravity-plugins/colab-deck/issues/33)) ([893d233](https://github.com/eatingDream-antigravity-plugins/colab-deck/commit/893d2332544a580ff2ccb2d99cce1464de656f76))

## [0.3.7](https://github.com/eatingDream-antigravity-plugins/colab-deck/compare/v0.3.6...v0.3.7) (2026-11-29)


### Bug Fixes

* **panel:** stretch 2-column settings grid cards to identical row height ([#30](https://github.com/eatingDream-antigravity-plugins/colab-deck/issues/30)) ([5e9260b](https://github.com/eatingDream-antigravity-plugins/colab-deck/commit/5e9260b2f0da05a3d087f2af4dae50cdfaecff74))

## [0.3.6](https://github.com/eatingDream-antigravity-plugins/colab-deck/compare/v0.3.5...v0.3.6) (2026-11-29)


### Bug Fixes

* **panel:** Clean-Slate responsive Colab Deck UI and panel-kit sync ([#28](https://github.com/eatingDream-antigravity-plugins/colab-deck/issues/28)) ([38925e6](https://github.com/eatingDream-antigravity-plugins/colab-deck/commit/38925e6dc4d928e47a10e7e949ba0e7b124bd567))

## [0.3.5](https://github.com/eatingDream-antigravity-plugins/colab-deck/compare/v0.3.4...v0.3.5) (2026-11-29)


### Bug Fixes

* **panel:** responsive wide layout, visibility-change error clear fix, and panel-kit v0.4.4 ([#26](https://github.com/eatingDream-antigravity-plugins/colab-deck/issues/26)) ([324e89b](https://github.com/eatingDream-antigravity-plugins/colab-deck/commit/324e89b8f9b7451cff16110c50eaea990cf39452))

## [0.3.4](https://github.com/eatingDream-antigravity-plugins/colab-deck/compare/v0.3.3...v0.3.4) (2026-11-28)


### Bug Fixes

* **panel:** adopt Panel Kit v0.4.2 theme and high-density compact layout ([2c87f6e](https://github.com/eatingDream-antigravity-plugins/colab-deck/commit/2c87f6e564c3f9593e787c3cea99397f8ac67b78))

## [0.3.3](https://github.com/eatingDream-antigravity-plugins/colab-deck/compare/v0.3.2...v0.3.3) (2026-11-28)


### Bug Fixes

* eliminate Frame-0 white flash, keep idle SWR fresh, and polish EN/ZH copy ([#21](https://github.com/eatingDream-antigravity-plugins/colab-deck/issues/21)) ([5cdbf95](https://github.com/eatingDream-antigravity-plugins/colab-deck/commit/5cdbf95e27faab3bd30af0144754cf01b298f101))

## [0.3.2](https://github.com/eatingDream-antigravity-plugins/colab-deck/compare/v0.3.1...v0.3.2) (2026-11-28)


### Performance Improvements

* add SSR boot snapshot, localStorage SWR hydration, and weak-net adaptive polling ([#18](https://github.com/eatingDream-antigravity-plugins/colab-deck/issues/18)) ([4179a88](https://github.com/eatingDream-antigravity-plugins/colab-deck/commit/4179a88691dd3c8907b927a445348803813183fe))

## [0.3.1](https://github.com/eatingDream-antigravity-plugins/colab-deck/compare/v0.3.0...v0.3.1) (2026-11-28)


### Bug Fixes

* **security:** harden git remote install, private dirs, and bounded reads ([#16](https://github.com/eatingDream-antigravity-plugins/colab-deck/issues/16)) ([37517fe](https://github.com/eatingDream-antigravity-plugins/colab-deck/commit/37517fe35da707b2c92fa43ce42550afd4315552))

## [0.3.0](https://github.com/eatingDream-antigravity-plugins/colab-deck/compare/v0.2.3...v0.3.0) (2026-11-27)


### Features

* Lucid Indigo 64 KiB TS panel, 7-day persisted balance chart, settings hot-reload, and P0 fixes ([#12](https://github.com/eatingDream-antigravity-plugins/colab-deck/issues/12)) ([72cd9a5](https://github.com/eatingDream-antigravity-plugins/colab-deck/commit/72cd9a5c3755124112ea1bf8dab49710a5fe01a3))

## [0.2.3](https://github.com/eatingDream-antigravity-plugins/colab-deck/compare/v0.2.2...v0.2.3) (2026-11-27)


### Bug Fixes

* **panel:** replace raw [?] placeholder badges with clear CLI and Browser labels ([#10](https://github.com/eatingDream-antigravity-plugins/colab-deck/issues/10)) ([0c0bcf6](https://github.com/eatingDream-antigravity-plugins/colab-deck/commit/0c0bcf6678e1be37b1f39b133549e8096b541758))

## [0.2.2](https://github.com/eatingDream-antigravity-plugins/colab-deck/compare/v0.2.1...v0.2.2) (2026-11-27)


### Bug Fixes

* unify Colab Deck titles, kebab-case URLs, curl installer, and outcome-first docs ([#8](https://github.com/eatingDream-antigravity-plugins/colab-deck/issues/8)) ([5a32fe7](https://github.com/eatingDream-antigravity-plugins/colab-deck/commit/5a32fe7d2aabddf81c0ae0f66b78563f7b1d5f3d))

## [0.2.1](https://github.com/eatingDream-antigravity-plugins/ColabDeck/compare/v0.2.0...v0.2.1) (2026-11-27)


### Bug Fixes

* update homepage, release badge, security policy, and colab-panel scope ([#6](https://github.com/eatingDream-antigravity-plugins/ColabDeck/issues/6)) ([7b1d1a4](https://github.com/eatingDream-antigravity-plugins/ColabDeck/commit/7b1d1a4457cc11aef2cd8cce5b252c16580e4f20))

## [0.2.0](https://github.com/eatingDream-antigravity-plugins/colab-mcp/compare/v0.1.0...v0.2.0) (2026-11-26)


### Features

* initial Colab Deck (colab-mcp) Antigravity plugin and MCP server ([7c2b10a](https://github.com/eatingDream-antigravity-plugins/colab-mcp/commit/7c2b10ad9ee58298c95a6ef4c5fb7f462d766b25))
