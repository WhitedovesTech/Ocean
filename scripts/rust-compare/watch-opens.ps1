# watch-opens.ps1 <folder> <stop file> <report file>
# Holds a read-write-handle oplock on every file under <folder>. Windows breaks
# it when another process opens that file for its data, so a broken one shows a
# read or write was attempted. Writes "armed <n>" first, then the opened files.
param([string]$Folder, [string]$Stop, [string]$Report)

Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
using System.Threading;
using Microsoft.Win32.SafeHandles;

public static class Oplock {
    [StructLayout(LayoutKind.Sequential)]
    public struct Input { public ushort Version; public ushort Length; public uint Level; public uint Flags; }
    [StructLayout(LayoutKind.Sequential)]
    public struct Output {
        public ushort Version; public ushort Length; public uint Original; public uint New;
        public uint Flags; public uint AccessMode; public ushort ShareMode;
    }
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern SafeFileHandle CreateFileW(string name, uint access, uint share, IntPtr security,
        uint disposition, uint flags, IntPtr template);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool DeviceIoControl(SafeFileHandle device, uint code, IntPtr input, int inputSize,
        IntPtr output, int outputSize, IntPtr returned, IntPtr overlapped);

    public class Held {
        public string Path; public SafeFileHandle Handle; public ManualResetEvent Broken;
    }

    public static Held Take(string path) {
        // Attribute access only, so taking one lock does not open the data.
        var handle = CreateFileW(path, 0x80000000, 0x7, IntPtr.Zero, 3, 0x40000000 | 0x02000000, IntPtr.Zero);
        if (handle.IsInvalid) throw new Exception("open " + path + ": " + Marshal.GetLastWin32Error());
        var held = new Held { Path = path, Handle = handle, Broken = new ManualResetEvent(false) };
        var input = Marshal.AllocHGlobal(Marshal.SizeOf(typeof(Input)));
        Marshal.StructureToPtr(new Input { Version = 1, Length = (ushort)Marshal.SizeOf(typeof(Input)), Level = 7, Flags = 1 }, input, false);
        var output = Marshal.AllocHGlobal(Marshal.SizeOf(typeof(Output)));
        var overlapped = Marshal.AllocHGlobal(Marshal.SizeOf(typeof(NativeOverlapped)));
        var native = new NativeOverlapped();
        native.EventHandle = held.Broken.SafeWaitHandle.DangerousGetHandle();
        Marshal.StructureToPtr(native, overlapped, false);
        bool done = DeviceIoControl(handle, 0x00090240, input, Marshal.SizeOf(typeof(Input)), output,
            Marshal.SizeOf(typeof(Output)), IntPtr.Zero, overlapped);
        int error = Marshal.GetLastWin32Error();
        // ERROR_IO_PENDING means the lock was granted and is being held.
        if (done || error != 997) throw new Exception("oplock " + path + ": " + error);
        return held;
    }
}
'@

$held = Get-ChildItem -LiteralPath $Folder -Recurse -File -Force | ForEach-Object { [Oplock]::Take($_.FullName) }
"armed $(@($held).Count)" | Set-Content -LiteralPath $Report -Encoding utf8
$opened = @{}
while (-not (Test-Path -LiteralPath $Stop)) {
    foreach ($one in $held) {
        if (-not $opened[$one.Path] -and $one.Broken.WaitOne(0)) {
            $opened[$one.Path] = $true
            "opened $($one.Path)" | Add-Content -LiteralPath $Report -Encoding utf8
            # Closing answers the break, so the other process goes on.
            $one.Handle.Dispose()
        }
    }
    Start-Sleep -Milliseconds 20
}
foreach ($one in $held) { $one.Handle.Dispose() }
"done" | Add-Content -LiteralPath $Report -Encoding utf8
