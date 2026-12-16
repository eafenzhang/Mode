module mode/remote-agent

// 原为 `go 1.10`：那个指令会让现代 Go 拒绝构建（`go: go.mod requires go >= ...`），
// 这也解释了为什么本包的 11 个测试从未在 CI 跑过。
// 代码只用标准库、没有泛型或新 API，提升指令不影响行为；取一个保守且仍受支持的版本，
// 保证 `go test ./...` 能在 CI 的 setup-go 上执行。
go 1.21
