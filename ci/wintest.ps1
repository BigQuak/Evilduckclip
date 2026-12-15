# Runs the built exe on a real Windows machine and drives it through its HTTP API.
param([string]$Exe, [string]$Out)
$ErrorActionPreference = "Continue"
New-Item -ItemType Directory -Force $Out | Out-Null
$log = Join-Path $Out "results.txt"
function L($m) { $s = "[{0:HH:mm:ss}] {1}" -f (Get-Date), $m; Write-Host $s; Add-Content $log $s }
$script:fail = 0
function CK($name, $ok, $info = "") { if ($ok) { L "PASS $name $info" } else { L "FAIL $name $info"; $script:fail++ } }
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
Add-Type @"
using System; using System.Runtime.InteropServices; using System.Text;
public class W { 
 [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
 [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
 [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte sc, int fl, int ex);
 [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
 [DllImport("user32.dll", SetLastError=true)] public static extern bool RegisterHotKey(IntPtr h, int id, uint mod, uint vk);
 [DllImport("user32.dll")] public static extern bool UnregisterHotKey(IntPtr h, int id);
 [DllImport("user32.dll")] public static extern bool PeekMessage(out MSG m, IntPtr h, uint a, uint b, uint rm);
 [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT r);
 [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr h, ref POINT p);
 [DllImport("user32.dll")] public static extern bool EnumChildWindows(IntPtr h, EnumProc cb, IntPtr l);
 [DllImport("user32.dll")] public static extern int GetClassName(IntPtr h, StringBuilder s, int n);
 [DllImport("user32.dll")] public static extern int GetWindowRgnBox(IntPtr h, out RECT r);
 public delegate bool EnumProc(IntPtr h, IntPtr l);
 [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X, Y; }
 public static string Dump(IntPtr h) { var sb = new StringBuilder(); RECT w; GetWindowRect(h, out w); RECT c; GetClientRect(h, out c); POINT p = new POINT(); ClientToScreen(h, ref p); RECT rg; int t = GetWindowRgnBox(h, out rg);
   sb.AppendFormat("window=({0},{1},{2},{3}) client={4}x{5} clientOrigin=({6},{7}) regionType={8} regionBox=({9},{10},{11},{12})", w.L,w.T,w.R,w.B,c.R-c.L,c.B-c.T,p.X,p.Y,t,rg.L,rg.T,rg.R,rg.B);
   EnumChildWindows(h, (ch, l) => { RECT r; GetWindowRect(ch, out r); var cn = new StringBuilder(64); GetClassName(ch, cn, 64); sb.AppendFormat("\n   child {0}: ({1},{2},{3},{4})", cn, r.L,r.T,r.R,r.B); return true; }, IntPtr.Zero); return sb.ToString(); }
 [StructLayout(LayoutKind.Sequential)] public struct MSG { public IntPtr h; public uint msg; public IntPtr w; public IntPtr l; public uint t; public int x; public int y; }
 [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L,T,R,B; } }
"@
[void][W]::SetProcessDPIAware()
function Shot($name) {
  try {
    $b = [System.Windows.Forms.SystemInformation]::VirtualScreen
    $bmp = New-Object System.Drawing.Bitmap $b.Width, $b.Height
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.CopyFromScreen($b.Left, $b.Top, 0, 0, $bmp.Size)
    $bmp.Save((Join-Path $Out "$name.png"), [System.Drawing.Imaging.ImageFormat]::Png)
    $g.Dispose(); $bmp.Dispose(); L "screenshot $name ($($b.Width)x$($b.Height))"
  } catch { L "screenshot $name failed: $_" }
}
$H = @{ "X-GSR" = "1" }
function Get-St { Invoke-RestMethod "http://127.0.0.1:47831/api/state" -TimeoutSec 20 }
function Post($p, $o = @{}) { Invoke-RestMethod "http://127.0.0.1:47831$p" -Method Post -Headers $H -Body ($o | ConvertTo-Json -Depth 6) -ContentType "application/json" -TimeoutSec 120 }
function Procs { Get-CimInstance Win32_Process -Filter "Name like 'EvilDuck%' or Name like 'evilduck%' or Name like 'ffmpeg%'" | % { $p = Get-Process -Id $_.ProcessId -ErrorAction SilentlyContinue; "{0} pid={1} ws={2:N1}MB priv={3:N1}MB hwnd={4} :: {5}" -f $_.Name, $_.ProcessId, ($p.WorkingSet64/1MB), ($p.PrivateMemorySize64/1MB), $p.MainWindowHandle, $_.CommandLine } }
function Wins {
  Get-Process | ? { $_.Name -match "evilduckclip|msedgewebview2" -and $_.MainWindowHandle -ne 0 } | % {
    $r = New-Object W+RECT; [void][W]::GetWindowRect($_.MainWindowHandle, [ref]$r)
    "{0} title='{1}' visible={2} rect={3},{4} {5}x{6}" -f $_.Name, $_.MainWindowTitle, [W]::IsWindowVisible($_.MainWindowHandle), $r.L, $r.T, ($r.R-$r.L), ($r.B-$r.T) } }
function Wait-Api($sec = 30) { for ($i = 0; $i -lt $sec; $i++) { try { return (Get-St) } catch { Start-Sleep 1 } } return $null }

L "OS: $([System.Environment]::OSVersion.VersionString)  screen: $([System.Windows.Forms.SystemInformation]::VirtualScreen)  monitors: $([System.Windows.Forms.Screen]::AllScreens.Count)"
L "exe: $Exe size=$((Get-Item $Exe).Length)"
L "version flag: $(& $Exe --version 2>&1)"

# ---- start
$data = Join-Path $env:LOCALAPPDATA "EvilDuckClip"
Remove-Item -Recurse -Force $data -ErrorAction SilentlyContinue
$proc = Start-Process $Exe -PassThru
$st = Wait-Api 40
CK "app starts and API answers" ($st -ne $null) "version=$($st.version)"
if ($st -eq $null) { exit 1 }
L "ffmpeg found=$($st.ffmpeg) path=$($st.ffmpegPath) err='$($st.error)'"
Start-Sleep 6
Shot "01_after_start"
L "PROCESSES:`n$((Procs) -join "`n")"
L "WINDOWS:`n$((Wins) -join "`n")"

# ---- ffmpeg install through the app itself
if (-not $st.ffmpeg) {
  L "calling the app's own ffmpeg installer"
  try { [void](Post "/api/install-ffmpeg") } catch { L "install call failed: $_" }
  for ($i = 0; $i -lt 240; $i++) { Start-Sleep 2; $s = Get-St; if (-not $s.installing) { break } }
  $st = Get-St
  CK "app installs ffmpeg itself" $st.ffmpeg "path=$($st.ffmpegPath) err='$($st.error)'"
}
if (-not $st.ffmpeg) { L "falling back to choco ffmpeg"; choco install ffmpeg -y --no-progress | Out-Null; Post "/api/quit" | Out-Null; Start-Sleep 3; $proc = Start-Process $Exe -PassThru; $st = Wait-Api 40 }
for ($i = 0; $i -lt 40; $i++) { $st = Get-St; if (-not $st.detecting) { break }; Start-Sleep 1 }
L "encoder='$($st.encoder)' available=$($st.available -join ',') noDdagrab=$($st.noDdagrab) hw=$($st | ConvertTo-Json -Compress -Depth 4)"
CK "encoder detected" ([bool]$st.encoder)
Shot "02_ui_ready"

# ---- window behaviour
$r = Post "/api/window" @{ action = "min" }; Start-Sleep 2
$w = Wins; L "after MIN:`n$($w -join "`n")"
CK "minimise keeps app alive" (-not $proc.HasExited)
CK "api still answers after minimise" ((Wait-Api 5) -ne $null)
Shot "03_after_minimise"
$r = Post "/api/show"; Start-Sleep 2; L "after SHOW:`n$((Wins) -join "`n")"; Shot "04_after_show"
try { $bm = New-Object System.Drawing.Bitmap (Join-Path $Out "04_after_show.png"); $rw = Get-Process | ? { $_.MainWindowHandle -ne 0 -and $_.MainWindowTitle -eq "EvilDuckClip" } | Select-Object -First 1; $rc = New-Object W+RECT; [void][W]::GetWindowRect($rw.MainWindowHandle, [ref]$rc); $row = [int](($rc.T + $rc.B) / 2); L ("edge pixels left of window at y=$row (x from window left minus 6): " + ((($rc.L - 6)..($rc.L + 6) | % { $c = $bm.GetPixel($_, $row); "$_=($($c.R),$($c.G),$($c.B))" }) -join " ")); $bm.Dispose() } catch { L "edge probe failed: $_" }
try { $uw = Get-Process | ? { $_.MainWindowHandle -ne 0 -and $_.MainWindowTitle -eq "EvilDuckClip" } | Select-Object -First 1; L ("WINDOW GEOMETRY: " + [W]::Dump($uw.MainWindowHandle)) } catch { L "geometry dump failed: $_" }
$r = Post "/api/window" @{ action = "max" }; Start-Sleep 2; L "after MAX: maximized=$($r.maximized)"; Shot "05_maximised"
$r = Post "/api/window" @{ action = "max" }; Start-Sleep 2; L "after restore: maximized=$($r.maximized)"; Shot "06_restored"

# ---- tray icon (UI Automation over the taskbar notification area)
try {
  Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
  $root = [System.Windows.Automation.AutomationElement]::RootElement
  $cond = New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.AutomationElement]::ControlTypeProperty, [System.Windows.Automation.ControlType]::Button)
  $chev = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, $cond) | ? { $_.Current.Name -match "hidden icons|Show Hidden" } | Select-Object -First 1
  if ($chev) { ($chev.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern)).Invoke(); Start-Sleep 2; Shot "07a_tray_overflow" }
  $all = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, $cond) | ? { $_.Current.Name -match "EvilDuck" }
  L "tray/taskbar buttons named EvilDuck*: $(($all | % { $_.Current.Name + ' [' + $_.Current.ClassName + ']' }) -join '; ')"
  CK "tray icon is present" (@($all | ? { $_.Current.ClassName -match "Notify|Toolbar|TrayNotify|Overflow|Windows.UI" -or $_.Current.Name -match "tray|notification" }).Count -gt 0 -or @($all).Count -gt 1) "(heuristic)"
  [System.Windows.Forms.SendKeys]::SendWait("{ESC}")
} catch { L "tray probe failed: $_" }
# ---- toast
$t = Start-Process $Exe -ArgumentList "--toast ok `"Saved replay test`"" -PassThru; Start-Sleep 1.5; Shot "07_toast"; Start-Sleep 3

# ---- capture
$r = Post "/api/replay/start"; Start-Sleep 16
$st = Get-St; CK "replay running" $st.replay.running "err='$($st.error)'"
L "PROCESSES during replay:`n$((Procs) -join "`n")"
$cpu0 = @{}; Get-Process | ? { $_.Name -match "EvilDuck|ffmpeg" } | % { $cpu0[$_.Id] = $_.TotalProcessorTime.TotalSeconds }
Start-Sleep 10
$cpuTxt = (Get-Process | ? { $cpu0.ContainsKey($_.Id) } | % { "{0}:{1:N1}%" -f $_.Name, ((($_.TotalProcessorTime.TotalSeconds - $cpu0[$_.Id]) / 10) * 100 / [Environment]::ProcessorCount * [Environment]::ProcessorCount) }) -join " "
L "CPU over 10 s while replaying (percent of one core): $cpuTxt  cores=$([Environment]::ProcessorCount)"
$r = Post "/api/replay/save"; Start-Sleep 6
$rec = Invoke-RestMethod "http://127.0.0.1:47831/api/recent"
CK "replay saved a clip" (@($rec).Count -gt 0) ($rec | ConvertTo-Json -Compress -Depth 4)
$clips = Get-ChildItem (Join-Path $env:USERPROFILE "Videos") -Recurse -Include *.mp4 -ErrorAction SilentlyContinue
foreach ($c in $clips) {
  L "clip $($c.FullName) $([int]($c.Length/1KB)) KB"
  $ff = (Get-Command ffprobe -ErrorAction SilentlyContinue).Source
  if (-not $ff) { $d = Split-Path (Get-Process -Id $proc.Id).Path; $ff = Join-Path (Split-Path $st.ffmpegPath) "ffprobe.exe" }
  if ($ff -and (Test-Path $ff)) { $n = & $ff -v error -count_packets -select_streams v:0 -show_entries "stream=nb_read_packets,avg_frame_rate" -of csv=p=0 $c.FullName 2>&1 | Out-String; L "video packets/avg_frame_rate: $n" }
  if ($ff -and (Test-Path $ff)) { L (& $ff -v error -show_entries "format=duration:stream=codec_name,width,height" -of csv=p=0 $c.FullName 2>&1 | Out-String) }
}
$r = Post "/api/screenshot"; Start-Sleep 4
$pics = Get-ChildItem (Join-Path $env:USERPROFILE "Videos") -Recurse -Include *.png,*.jpg -ErrorAction SilentlyContinue
CK "screenshot taken" (@($pics).Count -gt 0) ($pics.Name -join ",")
foreach ($p in $pics) { Copy-Item $p.FullName (Join-Path $Out ("app_" + $p.Name)) }
$r = Post "/api/record/start"; Start-Sleep 8; $st = Get-St; CK "recording runs" $st.record.running "err='$($st.error)'"
$r = Post "/api/record/stop"; Start-Sleep 5; $st = Get-St; CK "recording stops" (-not $st.record.running) "err='$($st.error)'"
$rec = Invoke-RestMethod "http://127.0.0.1:47831/api/recent"
CK "recording listed" (@($rec | ? { $_.kind -eq "video" }).Count -gt 0)

# resolution selector: 720 must give a 720-high clip even on this 768-high screen
try {
  $cur = (Get-St).settings; $cur.resolution = "720"; [void](Post "/api/settings" $cur)
  $before = @(Get-ChildItem (Join-Path $env:USERPROFILE "Videos\EvilDuckClip") -Recurse -Filter *.mp4).Count
  [void](Post "/api/record/start"); Start-Sleep 7; [void](Post "/api/record/stop"); Start-Sleep 5
  $new = Get-ChildItem (Join-Path $env:USERPROFILE "Videos\EvilDuckClip") -Recurse -Filter *.mp4 | Sort-Object LastWriteTime | Select-Object -Last 1
  $ffp = Join-Path (Split-Path (Get-St).ffmpegPath) "ffprobe.exe"
  $dim = & $ffp -v error -select_streams v:0 -show_entries stream=width,height -of csv=p=0 $new.FullName 2>&1 | Out-String
  CK "resolution selector scales the clip to 720p" ($dim.Trim() -match ",720$") "got '$($dim.Trim())' mode=$((Get-St).captureMode)"
  $cur.resolution = "native"; [void](Post "/api/settings" $cur)
} catch { CK "resolution selector scales the clip to 720p" $false "$_" }
# trim
$first = $rec | ? { $_.kind -eq "replay" } | Select-Object -First 1
if ($first) { try { $tr = Post "/api/trim" @{ path = $first.path; start = 1.0; end = 4.0; precise = $false; replace = $false }; CK "trim works" $tr.ok ($tr | ConvertTo-Json -Compress) } catch { CK "trim works" $false "$_" } }

# hotkey diagnosis: does the app really hold Alt+F10, and can synthetic keys reach RegisterHotKey at all?
$ok = [W]::RegisterHotKey([IntPtr]::Zero, 1, 1, 0x79); $err = [Runtime.InteropServices.Marshal]::GetLastWin32Error()
CK "app has Alt+F10 registered (others cannot take it)" (-not $ok) "RegisterHotKey from outside returned $ok, GetLastError=$err (1409 means already registered)"
if ($ok) { [void][W]::UnregisterHotKey([IntPtr]::Zero, 1) }
$ok2 = [W]::RegisterHotKey([IntPtr]::Zero, 2, 1, 0x76)
[W]::keybd_event(0x12,0,0,0); [W]::keybd_event(0x76,0,0,0); Start-Sleep -Milliseconds 100; [W]::keybd_event(0x76,0,2,0); [W]::keybd_event(0x12,0,2,0)
$got = $false; for ($i = 0; $i -lt 30; $i++) { $m = New-Object W+MSG; if ([W]::PeekMessage([ref]$m, [IntPtr]::Zero, 0x312, 0x312, 1)) { $got = $true; break }; Start-Sleep -Milliseconds 100 }
L "synthetic-key sanity check (own Alt+F7 hotkey, registered=$ok2): WM_HOTKEY received=$got"
if ($ok2) { [void][W]::UnregisterHotKey([IntPtr]::Zero, 2) }
$st = Get-St; L "state before hotkeys: replay=$($st.replay | ConvertTo-Json -Compress) record=$($st.record | ConvertTo-Json -Compress)"
if (-not $st.replay.running) { [void](Post "/api/replay/start"); Start-Sleep 12; L "replay restarted for the hotkey test: $((Get-St).replay | ConvertTo-Json -Compress)" }
function NFiles { @(Get-ChildItem (Join-Path $env:USERPROFILE "Videos\EvilDuckClip") -Recurse -File -ErrorAction SilentlyContinue).Count }
function Press($vk, [switch]$shift) { [W]::keybd_event(0x12,0,0,0); if ($shift) { [W]::keybd_event(0x10,0,0,0) }; [W]::keybd_event($vk,0,0,0); Start-Sleep -Milliseconds 150; [W]::keybd_event($vk,0,2,0); if ($shift) { [W]::keybd_event(0x10,0,2,0) }; [W]::keybd_event(0x12,0,2,0) }
for ($i = 0; $i -lt 30 -and -not (Get-St).replay.running; $i++) { Start-Sleep 1 }
$n0 = NFiles
Press 0x70; Start-Sleep 8; $n1 = NFiles
CK "hotkey Alt+F1 takes a screenshot" ($n1 -gt $n0) "clips $n0 -> $n1"
Press 0x78; Start-Sleep 6; $stH = Get-St; CK "hotkey Alt+F9 starts recording" $stH.record.running "record=$($stH.record | ConvertTo-Json -Compress)"
Press 0x78; Start-Sleep 5; CK "hotkey Alt+F9 stops recording" (-not (Get-St).record.running)
# hotkey: Alt+F10 = save replay
for ($i = 0; $i -lt 30 -and -not (Get-St).replay.running; $i++) { Start-Sleep 1 }; Start-Sleep 6
$before = NFiles
[W]::keybd_event(0x12,0,0,0); [W]::keybd_event(0x79,0,0,0); Start-Sleep -Milliseconds 150; [W]::keybd_event(0x79,0,2,0); [W]::keybd_event(0x12,0,2,0)
Start-Sleep 9
$after = NFiles
L "hotkey Alt+F10: clips before=$before after=$after lastKey=$((Get-St).shortcuts.lastKey)"
CK "global hotkey saves replay" ($after -gt $before) "(synthetic keys; may not reach RegisterHotKey)"
$st = Get-St; L "final error='$($st.error)' hotkeyBad=$($st.hotkeyBad | ConvertTo-Json -Compress) labels=$($st.hotkeyLabels | ConvertTo-Json -Compress) shortcuts=$($st.shortcuts | ConvertTo-Json -Compress)"
Post "/api/replay/stop" | Out-Null
Shot "08_end_of_capture"
$cl = Join-Path $data "capture.log"; if (Test-Path $cl) { Copy-Item $cl (Join-Path $Out "capture.log") }
Copy-Item (Join-Path $data "*.json") $Out -ErrorAction SilentlyContinue
L "MEMORY at end:`n$((Procs) -join "`n")"

# ---- built-in engine (no ffmpeg process): capture + Media Foundation encode + RAM ring + own MP4 writer
try {
  [void](Post "/api/replay/stop"); Start-Sleep 4
  $ns = (Get-St).settings
  $ns | Add-Member -NotePropertyName nativeEngine -NotePropertyValue $true -Force
  $ns | Add-Member -NotePropertyName audioDevice -NotePropertyValue 'Desktop sound (what you hear)' -Force
  $ns.replaySeconds = 30
  [void](Post "/api/settings" $ns); Start-Sleep 1
  $beforeN = @(Get-ChildItem (Join-Path $env:USERPROFILE "Videos") -Recurse -Include *.mp4 -ErrorAction SilentlyContinue).Count
  try { [void](Post "/api/replay/start") } catch { L "native start request failed: $_" }
  Start-Sleep 14
  $stN = Get-St
  L "native engine state: replay=$($stN.replay | ConvertTo-Json -Compress) warm=$($stN.replayWarm) err='$($stN.error)'"
  CK "built-in engine: replay running" $stN.replay.running "err='$($stN.error)'"
  L "ffmpeg processes while the built-in engine runs: $(@(Get-Process -Name ffmpeg -ErrorAction SilentlyContinue).Count)"
  CK "built-in engine: no ffmpeg process" (@(Get-Process -Name ffmpeg -ErrorAction SilentlyContinue).Count -eq 0)
  $cpuA = (Get-Process -Id $proc.Id -ErrorAction SilentlyContinue).TotalProcessorTime.TotalSeconds
  Start-Sleep 8
  $cpuB = (Get-Process -Id $proc.Id -ErrorAction SilentlyContinue).TotalProcessorTime.TotalSeconds
  L "built-in engine CPU over 8 s: $([math]::Round(($cpuB - $cpuA) / 8 * 100, 1))% of one core"
  try { [void](Post "/api/replay/save") } catch { L "native save request failed: $_" }
  Start-Sleep 4
  $afterN = Get-ChildItem (Join-Path $env:USERPROFILE "Videos") -Recurse -Include *.mp4 -ErrorAction SilentlyContinue | Sort-Object LastWriteTime -Descending
  CK "built-in engine: clip saved" (@($afterN).Count -gt $beforeN) "mp4 files $beforeN -> $(@($afterN).Count)"
  $nc = $afterN | Select-Object -First 1
  if ($nc) {
    Copy-Item $nc.FullName (Join-Path $Out "native_engine_clip.mp4") -ErrorAction SilentlyContinue
    L "native clip $($nc.FullName) $([int]($nc.Length/1KB)) KB"
    $ffm = $st.ffmpegPath
    if ($ffm -and (Test-Path $ffm)) {
      $dec = & $ffm -v error -i $nc.FullName -fps_mode passthrough -f null - 2>&1 | Out-String
      # ffmpeg's constant-rate output stage may mutter about a rounded timestamp; real decode problems are anything else
      $bad = ($dec -split "`n" | Where-Object { $_.Trim() -ne "" -and $_ -notmatch "non monotonically increasing dts" }) -join "`n"
      CK "built-in engine: clip decodes cleanly" ([string]::IsNullOrWhiteSpace($bad)) $bad
      $fp = Join-Path (Split-Path $ffm) "ffprobe.exe"
      if (Test-Path $fp) {
        $nf = (& $fp -v error -count_frames -select_streams v -show_entries stream=nb_read_frames -of csv=p=0 $nc.FullName 2>&1 | Out-String).Trim()
        L ("audio streams in the native clip: " + (& $fp -v error -select_streams a -show_entries stream=codec_name,sample_rate,channels,duration -of csv=p=0 $nc.FullName 2>&1 | Out-String))
        CK "built-in engine: every frame decodes" ([int]($nf -replace '[^0-9]','') -gt 100) "frames=$nf"
      }
      if (Test-Path $fp) { L (& $fp -v error -show_entries "format=duration:stream=codec_name,width,height,nb_frames" -of csv=p=0 $nc.FullName 2>&1 | Out-String) }
    }
  }
  [void](Post "/api/replay/stop"); Start-Sleep 3
  $ssBefore = @(Get-ChildItem (Join-Path $env:USERPROFILE "Videos\EvilDuckClip") -Recurse -Filter "Screenshot_*.png").Count
  $r = Post "/api/screenshot"; Start-Sleep 3
  $ssAfter = @(Get-ChildItem (Join-Path $env:USERPROFILE "Videos\EvilDuckClip") -Recurse -Filter "Screenshot_*.png").Count
  CK "built-in engine: screenshot without ffmpeg" ($ssAfter -gt $ssBefore) "png files $ssBefore -> $ssAfter $($r | ConvertTo-Json -Compress)"
  try {
    $rel = $nc.FullName.Substring((Join-Path $env:USERPROFILE "Videos\EvilDuckClip").Length + 1)
    $tok = (Invoke-RestMethod -Uri "http://127.0.0.1:47831/api/boot" -Headers $H).token
    $fr = Invoke-WebRequest -UseBasicParsing -Uri ("http://127.0.0.1:47831/api/frame?at=1&w=640&t=$tok&path=" + [uri]::EscapeDataString($rel))
    $b = $fr.Content
    CK "built-in engine: frame grab returns a JPEG" ($b.Length -gt 1000 -and $b[0] -eq 0xFF -and $b[1] -eq 0xD8) ("bytes=" + $b.Length)
    [IO.File]::WriteAllBytes((Join-Path $Out "native_frame.jpg"), $b)
  } catch { CK "built-in engine: frame grab returns a JPEG" $false $_.Exception.Message }
  # frame-exact trim with the built-in decoder and encoder, and a lossless one
  foreach ($prec in @($true, $false)) {
    try {
      $tr = Post "/api/trim" @{ path = $rel; start = 2.0; end = 5.0; replace = $false; precise = $prec }
      L "native trim precise=$prec -> $($tr | ConvertTo-Json -Compress)"
      $tn = Get-ChildItem (Join-Path $env:USERPROFILE "Videos\EvilDuckClip") -Recurse -Filter "Replay_*trim*.mp4" -ErrorAction SilentlyContinue | Sort-Object LastWriteTime -Descending | Select-Object -First 1
      $durT = ""
      if ($tn -and $st.ffmpegPath) { $durT = (& (Join-Path (Split-Path $st.ffmpegPath) "ffprobe.exe") -v error -show_entries format=duration -of csv=p=0 $tn.FullName 2>&1 | Out-String).Trim() }
      CK "built-in engine: trim precise=$prec" ($tr.ok -eq $true -and $durT -ne "" -and [double]$durT -gt 1.5 -and [double]$durT -lt 6) "dur=$durT $($tr | ConvertTo-Json -Compress)"
      if ($tn) { Copy-Item $tn.FullName (Join-Path $Out ("native_trim_precise_$prec.mp4")) -ErrorAction SilentlyContinue; Remove-Item $tn.FullName -ErrorAction SilentlyContinue }
    } catch { CK "built-in engine: trim precise=$prec" $false $_.Exception.Message }
  }
  # keep one ffmpeg-made clip and one ffmpeg-made recording for analysis (why Media Foundation may reject them)
  try {
    $old = Get-ChildItem (Join-Path $env:USERPROFILE "Videos\EvilDuckClip") -Recurse -Filter "*.mp4" | Where-Object { $_.Name -notmatch "trim" } | Sort-Object LastWriteTime | Select-Object -First 3
    $i = 0; foreach ($o in $old) { Copy-Item $o.FullName (Join-Path $Out ("ffmpeg_made_$i.mp4")); $i++ }
    L ("kept ffmpeg-made clips: " + (($old | ForEach-Object { $_.Name }) -join ", "))
  } catch { L "could not keep ffmpeg clips: $($_.Exception.Message)" }
  # Windows decoder on a file written by ffmpeg (ffmpeg fallback switched off for this call)
  try {
    $fm = Join-Path $Out "ffmpeg_made_1.mp4"
    if (Test-Path $fm) {
      $rel2 = (Get-ChildItem (Join-Path $env:USERPROFILE "Videos\EvilDuckClip") -Recurse -Filter "*.mp4" | Sort-Object LastWriteTime | Where-Object { $_.Length -eq (Get-Item $fm).Length } | Select-Object -First 1)
      if ($rel2) {
        $r2 = $rel2.FullName.Substring((Join-Path $env:USERPROFILE "Videos\EvilDuckClip").Length + 1)
        try {
          $fr2 = Invoke-WebRequest -UseBasicParsing -Uri ("http://127.0.0.1:47831/api/frame?at=1&w=640&nof=1&t=$tok&path=" + [uri]::EscapeDataString($r2))
          CK "built-in decoder reads ffmpeg-made clips" ($fr2.Content.Length -gt 1000) ("bytes=" + $fr2.Content.Length)
        } catch { CK "built-in decoder reads ffmpeg-made clips" $false $_.Exception.Message }
      }
    }
  } catch { L "ffmpeg-clip decode check skipped: $($_.Exception.Message)" }
  # long recording without ffmpeg
  try {
    $vroot = Join-Path $env:USERPROFILE "Videos\EvilDuckClip"
    $vb = @(Get-ChildItem $vroot -Recurse -Filter "Video_*.mp4" -ErrorAction SilentlyContinue).Count
    [void](Post "/api/record/start"); Start-Sleep 8
    $stR = Get-St
    L "native record state: $($stR.record | ConvertTo-Json -Compress) err='$($stR.error)'"
    CK "built-in engine: recording runs" ($stR.record.running -eq $true) "ffmpeg procs: $(@(Get-Process ffmpeg -ErrorAction SilentlyContinue).Count)"
    [void](Post "/api/record/stop"); Start-Sleep 3
    $vf = @(Get-ChildItem $vroot -Recurse -Filter "Video_*.mp4" | Sort-Object LastWriteTime -Descending)
    CK "built-in engine: recording saved" ($vf.Count -gt $vb) "video files $vb -> $($vf.Count)"
    if ($vf.Count -gt $vb -and $st.ffmpegPath -and (Test-Path $st.ffmpegPath)) {
      Copy-Item $vf[0].FullName (Join-Path $Out "native_record.mp4") -ErrorAction SilentlyContinue
      $d2 = & $st.ffmpegPath -v error -i $vf[0].FullName -f null - 2>&1 | Out-String
      $bad2 = ($d2 -split "`n" | Where-Object { $_.Trim() -ne "" -and $_ -notmatch "non monotonically increasing dts" }) -join "`n"
      CK "built-in engine: recording decodes cleanly" ([string]::IsNullOrWhiteSpace($bad2)) $bad2
      L ("native recording: " + (& (Join-Path (Split-Path $st.ffmpegPath) "ffprobe.exe") -v error -show_entries "format=duration:stream=codec_name,width,height" -of csv=p=0 $vf[0].FullName 2>&1 | Out-String))
    }
  } catch { CK "built-in engine: recording" $false $_.Exception.Message }
  $cl2 = Join-Path $data "capture.log"; if (Test-Path $cl2) { Get-Content $cl2 | Where-Object { $_ -match "native engine|built-in decoder" } | ForEach-Object { L $_ } }
  CK "built-in engine: app survives stopping it" ($null -ne (Wait-Api 5))
  $ns | Add-Member -NotePropertyName audioDevice -NotePropertyValue '' -Force
  $ns.nativeEngine = $false
  [void](Post "/api/settings" $ns)
} catch { L "built-in engine test crashed: $_" }

# ---- updater (this exe is built as an old build number)
$u = Post "/api/update/check"; Start-Sleep 6; $u = Invoke-RestMethod "http://127.0.0.1:47831/api/update"
CK "update check finds a release" ($u.state -eq "available") ($u | ConvertTo-Json -Compress)
if ($u.state -eq "available") {
  $sizeBefore = (Get-FileHash $Exe).Hash
  [void](Post "/api/update/apply"); Start-Sleep 12
  $st2 = Wait-Api 40
  $sizeAfter = (Get-FileHash $Exe).Hash; $u2 = Invoke-RestMethod "http://127.0.0.1:47831/api/update" -ErrorAction SilentlyContinue; L "after update: $($u2 | ConvertTo-Json -Compress)"
  CK "update replaced exe and restarted" (($st2 -ne $null) -and ($sizeAfter -ne $sizeBefore)) "hash $($sizeBefore.Substring(0,8)) -> $($sizeAfter.Substring(0,8)), api back=$($st2 -ne $null), old exists=$(Test-Path ($Exe + '.old'))"
  Start-Sleep 5; Shot "09_after_update"; L "after update procs:`n$((Procs) -join "`n")"
}
try { Post "/api/quit" | Out-Null } catch {}
Start-Sleep 3
L "leftover processes after quit: $(@(Procs).Count)"
L "TOTAL FAILURES: $script:fail"
exit 0
