import CSquishCore
import Foundation

@_silgen_name("squish_cli_run_packed")
private func squish_cli_run_packed(_ bytes: UnsafePointer<UInt8>?, _ len: Int) -> Int32

// Run as `squish` (the symlink Settings › Automation installs, or Homebrew's), this binary is
// the command-line tool; otherwise it's the app.
if CommandLine.arguments.first.map({ URL(fileURLWithPath: $0).lastPathComponent }) == "squish" {
    let packed = Array(CommandLine.arguments.dropFirst().joined(separator: "\0").utf8)
    let code = packed.withUnsafeBufferPointer { buf in
        squish_cli_run_packed(buf.baseAddress, buf.count)
    }
    exit(code)
}
SquishApp.main()
