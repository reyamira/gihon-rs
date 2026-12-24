import Foundation

let native = Process()
native.executableURL = URL(fileURLWithPath: "bin/native")
try native.run()
native.waitUntilExit()
print("wrapper \(version)")
