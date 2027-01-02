# Test build

Source commit: 61dba9779e6d5ba22b3e20213068edd5f5d757ae
Run: https://github.com/WhitedovesTech/Ocean/actions/runs/53265898762

## Beside Ocean.exe (resources)
- app.asar.unpacked
- node_modules
- resource-monitor
- rust-server
- server-compile-cache
- server.asar.unpacked
- app.asar
- server.asar
- rust-server/fff_c.dll (12015104 bytes)
- rust-server/ocean-server.exe (75283968 bytes)

## Proof with decoy .t3
```
ok   the folder typed: "D:\\a\\_temp\\prove.t3\\desktop-app-7032-1798875366003\\harbor"
ok   first run: project added and chat answered: true
ok   the Rust server is running: ["Ocean.exe","Ocean.exe","Ocean.exe","Ocean.exe","ocean-server.exe","conhost.exe","cmd.exe","conhost.exe","node.exe"]
ok   the device helper: ["Success","Success",true]
ok   the browser helper: ["Success",true]
ok   speech status: {"supported":true,"state":"missing-model","modelId":"handy-computer/parakeet-unified-en-0.6b-gguf","model":"Parakeet Unified English 0.6B","size":731357568,"supportsStreaming":true,"supportsBufferedStreaming":true,"supportsModelLinking":true,"supportsStreamPcm16":true,"supportsConcurrentPreparation":true,"supportsTranslation":false,"languages":["en"],"supportsLanguageDetection":false,"acceleration":"auto","benchmarkTier":"cpu","modelUnloadTimeout":"min_15","modelLoadState":"unloaded","gpuDevices":[]}
ok   the package's files: {"rust-server/ocean-server.exe":true,"rust-server/fff_c.dll":true,"app.asar":true,"server.asar":true,"server bundle in the archive":true,"licence notices lack":""}
ok   the packaged speech engine: {"answered":true,"errors":""}
ok   closing leaves no process: {"code":0,"seconds":{"app":0.418,"all":0.418},"processes":["Ocean.exe","Ocean.exe","Ocean.exe","Ocean.exe","ocean-server.exe","Ocean.exe","conhost.exe","cmd.exe","Ocean.exe","Ocean.exe","conhost.exe","node.exe"],"left":[]}
ok   reopened: chat and answer are there: true
ok   the app restarts an ended server: {"before":5032,"after":7552}
ok   a chat works after the restart: true
ok   closing again leaves no process: {"code":0,"seconds":{"app":0.167,"all":0.167},"processes":["Ocean.exe","Ocean.exe","Ocean.exe","Ocean.exe","ocean-server.exe","conhost.exe","cmd.exe","conhost.exe","node.exe"],"left":[]}
ok   errors in the window's console: []
ok   the user's PATH is unchanged: true
ok   the ocean:// link handler: "untouched"
ok   the other folder: {"files":5,"opened":[],"unchanged":true}
details and pictures in D:\a\_temp\prove.t3\desktop-app-7032-1798875366003 and D:\a\_temp\prove.t3\desktop-app-7032-1798875366003\shots
ok   the folder typed: "D:\\a\\_temp\\prove.t3\\desktop-app-2556-1798875639382\\harbor"
ok   first run: project added and chat answered: true
ok   the Rust server is running: ["Ocean.exe","Ocean.exe","Ocean.exe","Ocean.exe","ocean-server.exe","conhost.exe","cmd.exe","conhost.exe","node.exe"]
ok   the device helper: ["Success","Success",true]
ok   the browser helper: ["Success",true]
ok   speech status: {"supported":true,"state":"missing-model","modelId":"handy-computer/parakeet-unified-en-0.6b-gguf","model":"Parakeet Unified English 0.6B","size":731357568,"supportsStreaming":true,"supportsBufferedStreaming":true,"supportsModelLinking":true,"supportsStreamPcm16":true,"supportsConcurrentPreparation":true,"supportsTranslation":false,"languages":["en"],"supportsLanguageDetection":false,"acceleration":"auto","benchmarkTier":"cpu","modelUnloadTimeout":"min_15","modelLoadState":"unloaded","gpuDevices":[]}
ok   the package's files: {"rust-server/ocean-server.exe":true,"rust-server/fff_c.dll":true,"app.asar":true,"server.asar":true,"server bundle in the archive":true,"licence notices lack":""}
ok   the packaged speech engine: {"answered":true,"errors":""}
ok   closing leaves no process: {"code":0,"seconds":{"app":0.198,"all":0.198},"processes":["Ocean.exe","Ocean.exe","Ocean.exe","Ocean.exe","ocean-server.exe","Ocean.exe","conhost.exe","cmd.exe","Ocean.exe","Ocean.exe","conhost.exe","node.exe"],"left":[]}
ok   reopened: chat and answer are there: true
ok   the app restarts an ended server: {"before":7040,"after":8008}
ok   a chat works after the restart: true
ok   closing again leaves no process: {"code":0,"seconds":{"app":0.167,"all":0.167},"processes":["Ocean.exe","Ocean.exe","Ocean.exe","Ocean.exe","ocean-server.exe","conhost.exe","cmd.exe","conhost.exe","node.exe"],"left":[]}
ok   errors in the window's console: []
ok   the user's PATH is unchanged: true
ok   the ocean:// link handler: "untouched"
ok   the other folder: {"files":5,"opened":[],"unchanged":true}
details and pictures in D:\a\_temp\prove.t3\desktop-app-2556-1798875639382 and D:\a\_temp\prove.t3\desktop-app-2556-1798875639382\shots
```

## Proof with decoy .ocean
```
ok   the folder typed: "D:\\a\\_temp\\prove.ocean\\desktop-app-2468-1798875509912\\harbor"
ok   first run: project added and chat answered: true
ok   the Rust server is running: ["Ocean.exe","Ocean.exe","Ocean.exe","Ocean.exe","ocean-server.exe","conhost.exe","cmd.exe","conhost.exe","node.exe"]
ok   the device helper: ["Success","Success",true]
ok   the browser helper: ["Success",true]
ok   speech status: {"supported":true,"state":"missing-model","modelId":"handy-computer/parakeet-unified-en-0.6b-gguf","model":"Parakeet Unified English 0.6B","size":731357568,"supportsStreaming":true,"supportsBufferedStreaming":true,"supportsModelLinking":true,"supportsStreamPcm16":true,"supportsConcurrentPreparation":true,"supportsTranslation":false,"languages":["en"],"supportsLanguageDetection":false,"acceleration":"auto","benchmarkTier":"cpu","modelUnloadTimeout":"min_15","modelLoadState":"unloaded","gpuDevices":[]}
ok   the package's files: {"rust-server/ocean-server.exe":true,"rust-server/fff_c.dll":true,"app.asar":true,"server.asar":true,"server bundle in the archive":true,"licence notices lack":""}
ok   the packaged speech engine: {"answered":true,"errors":""}
ok   closing leaves no process: {"code":0,"seconds":{"app":0.23,"all":0.23},"processes":["Ocean.exe","Ocean.exe","Ocean.exe","Ocean.exe","ocean-server.exe","Ocean.exe","conhost.exe","cmd.exe","Ocean.exe","Ocean.exe","conhost.exe","node.exe"],"left":[]}
ok   reopened: chat and answer are there: true
ok   the app restarts an ended server: {"before":2536,"after":3132}
ok   a chat works after the restart: true
ok   closing again leaves no process: {"code":0,"seconds":{"app":0.154,"all":0.154},"processes":["Ocean.exe","Ocean.exe","Ocean.exe","Ocean.exe","ocean-server.exe","conhost.exe","cmd.exe","conhost.exe","node.exe"],"left":[]}
ok   errors in the window's console: []
ok   the user's PATH is unchanged: true
ok   the ocean:// link handler: "untouched"
ok   the other folder: {"files":5,"opened":[],"unchanged":true}
details and pictures in D:\a\_temp\prove.ocean\desktop-app-2468-1798875509912 and D:\a\_temp\prove.ocean\desktop-app-2468-1798875509912\shots
ok   the folder typed: "D:\\a\\_temp\\prove.ocean\\desktop-app-8944-1798875768382\\harbor"
ok   first run: project added and chat answered: true
ok   the Rust server is running: ["Ocean.exe","Ocean.exe","Ocean.exe","Ocean.exe","ocean-server.exe","conhost.exe","cmd.exe","conhost.exe","node.exe"]
ok   the device helper: ["Success","Success",true]
ok   the browser helper: ["Success",true]
ok   speech status: {"supported":true,"state":"missing-model","modelId":"handy-computer/parakeet-unified-en-0.6b-gguf","model":"Parakeet Unified English 0.6B","size":731357568,"supportsStreaming":true,"supportsBufferedStreaming":true,"supportsModelLinking":true,"supportsStreamPcm16":true,"supportsConcurrentPreparation":true,"supportsTranslation":false,"languages":["en"],"supportsLanguageDetection":false,"acceleration":"auto","benchmarkTier":"cpu","modelUnloadTimeout":"min_15","modelLoadState":"unloaded","gpuDevices":[]}
ok   the package's files: {"rust-server/ocean-server.exe":true,"rust-server/fff_c.dll":true,"app.asar":true,"server.asar":true,"server bundle in the archive":true,"licence notices lack":""}
ok   the packaged speech engine: {"answered":true,"errors":""}
ok   closing leaves no process: {"code":0,"seconds":{"app":0.21,"all":0.21},"processes":["Ocean.exe","Ocean.exe","Ocean.exe","Ocean.exe","ocean-server.exe","Ocean.exe","conhost.exe","cmd.exe","Ocean.exe","Ocean.exe","conhost.exe","node.exe"],"left":[]}
ok   reopened: chat and answer are there: true
ok   the app restarts an ended server: {"before":9056,"after":5008}
ok   a chat works after the restart: true
ok   closing again leaves no process: {"code":0,"seconds":{"app":0.151,"all":0.151},"processes":["Ocean.exe","Ocean.exe","Ocean.exe","Ocean.exe","ocean-server.exe","conhost.exe","cmd.exe","conhost.exe","node.exe"],"left":[]}
ok   errors in the window's console: []
ok   the user's PATH is unchanged: true
ok   the ocean:// link handler: "untouched"
ok   the other folder: {"files":5,"opened":[],"unchanged":true}
details and pictures in D:\a\_temp\prove.ocean\desktop-app-8944-1798875768382 and D:\a\_temp\prove.ocean\desktop-app-8944-1798875768382\shots
```

Result: success
Run: https://github.com/WhitedovesTech/Ocean/actions/runs/53265898762
