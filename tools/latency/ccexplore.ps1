# What tmux sends a control-mode client, step by step, against a throwaway
# server with the user's tmux config (see remote/cc-explore-setup.sh). Each
# step sends commands and prints what came back within a moment: command
# replies (%begin/%end/%error), notifications (%layout-change, %window-add,
# ...) and pane output (%output, decoded and shortened).
#   .\ccexplore.ps1
param([string[]]$Only)
. "$PSScriptRoot\common.ps1"
Add-Type @"
using System; using System.Collections.Concurrent; using System.IO; using System.Text; using System.Threading;
public static class CcLines {
  public static ConcurrentQueue<string> Q = new ConcurrentQueue<string>();
  public static void Start(Stream s) {
    new Thread(() => {
      var r = new StreamReader(s, new UTF8Encoding(false));
      try { string l; while ((l = r.ReadLine()) != null) Q.Enqueue(l); } catch { }
      Q.Enqueue("<<stream closed>>");
    }) { IsBackground = true }.Start();
  }
  // %output's octal escapes (\ooo) back to text, control characters shown.
  public static string Decode(string s) {
    var bytes = new System.Collections.Generic.List<byte>();
    for (int i = 0; i < s.Length; i++) {
      if (s[i] == '\\' && i + 3 < s.Length + 0 && i + 3 <= s.Length - 1 + 1 && i + 3 < s.Length + 1) {
        try { bytes.Add(Convert.ToByte(s.Substring(i + 1, 3), 8)); i += 3; continue; } catch { }
      }
      foreach (var b in Encoding.UTF8.GetBytes(s[i].ToString())) bytes.Add(b);
    }
    var t = Encoding.UTF8.GetString(bytes.ToArray()); var sb = new StringBuilder();
    foreach (var c in t) { if (c == 27) sb.Append("^["); else if (c < 32) sb.Append("^" + (char)(c + 64)); else sb.Append(c); }
    return sb.ToString();
  }
}
"@
$h = Get-SshHost
Send-RemoteScripts
$ssh = 'C:\Windows\System32\OpenSSH\ssh.exe'
$name = "svbench-cc-$([guid]::NewGuid().ToString('N').Substring(0, 8))"
$p = $null
function Show([string]$title, [string[]]$cmds, [int]$waitMs = 800) {
    if ($Only -and -not ($Only | Where-Object { $title -like "*$_*" })) { return }
    "`n=== $title"
    $junk = $null; while ([CcLines]::Q.TryDequeue([ref]$junk)) { }
    foreach ($c in $cmds) {
        "  > $c"
        $b = [Text.Encoding]::UTF8.GetBytes("$c`n"); $script:in.Write($b, 0, $b.Length); $script:in.Flush()
        Start-Sleep -Milliseconds 150
    }
    Start-Sleep -Milliseconds $waitMs
    $l = $null; $n = 0
    while ([CcLines]::Q.TryDequeue([ref]$l)) {
        $n++
        if ($n -gt 60) { continue }
        $show = if ($l -match '^%(output|extended-output) (%\d+) (.*)$') { "%output $($Matches[2]): $([CcLines]::Decode($Matches[3]))" } else { $l }
        if ($show.Length -gt 200) { $show = $show.Substring(0, 200) + '...' }
        "  $show"
    }
    if ($n -gt 60) { "  ... $($n - 60) more lines" }
}
try {
    ssh -o BatchMode=yes $h "sh /tmp/svanterm-bench/cc-explore-setup.sh $name"
    $psi = [Diagnostics.ProcessStartInfo]::new($ssh)
    foreach ($a in @('-o', 'BatchMode=yes', '-T', $h, "exec tmux -L $name -C attach -t cc")) { $psi.ArgumentList.Add($a) }
    $psi.RedirectStandardInput = $true; $psi.RedirectStandardOutput = $true; $psi.RedirectStandardError = $true; $psi.UseShellExecute = $false
    $p = [Diagnostics.Process]::Start($psi)
    $script:in = $p.StandardInput.BaseStream
    [CcLines]::Start($p.StandardOutput.BaseStream)

    Show 'attach: what arrives first' @() 1500
    Show 'size the client' @('refresh-client -C 200x50')
    Show 'panes and layout' @("list-panes -F '#{pane_id} #{pane_left},#{pane_top} #{pane_width}x#{pane_height} active=#{pane_active} cmd=#{pane_current_command} path=#{pane_current_path} title=#{pane_title}'", "list-windows -F '#{window_id} #{window_name} #{window_layout} flags=#{window_flags}'")
    Show 'split (plain command)' @('split-window -h') 1000
    Show 'zoom and unzoom' @('resize-pane -Z', 'resize-pane -Z') 1000
    Show 'type into a pane (raw bytes, hex)' @('send-keys -t %0 -H 65 63 68 6f 20 68 69 0d') 800
    Show 'history: print 3000 lines, then capture' @("send-keys -t %0 -l 'seq 1 3000'", 'send-keys -t %0 Enter') 1500
    Show 'capture-pane: last screen with styles' @('capture-pane -p -e -t %1 -S -3') 600
    Show 'capture-pane: whole history size' @("run-shell 'tmux -L $name capture-pane -p -J -S - -t %0 | wc -l'") 800
    Show 'your root binding M-+ via send-keys -K (split right)' @('send-keys -K -t %0 M-+') 1000
    Show 'your root binding M-m via send-keys -K (zoom)' @('send-keys -K -t %0 M-m', 'send-keys -K -t %0 M-m') 1000
    Show 'Ctrl+Enter via send-keys -K into cat -v' @("send-keys -t %0 -l 'cat -v'", 'send-keys -t %0 Enter', 'send-keys -K -t %0 C-Enter', 'send-keys -K -t %0 S-Enter', 'send-keys -t %0 C-c') 1200
    Show 'prefix M-b then c (new window) via send-keys -K' @('send-keys -K -t %0 M-b', 'send-keys -K -t %0 c') 1000
    Show 'window switching M-h / M-l' @('send-keys -K M-h', 'send-keys -K M-l') 800
    Show 'copy mode (C-f): does anything render?' @('send-keys -K C-f', 'send-keys -K q') 1000
    Show 'command prompt (M-.)' @('send-keys -K M-.', 'send-keys -K Escape') 1000
    Show 'display-menu' @('display-menu -x 0 -y 0 -T test A a { display-message hi }') 1000
    Show 'display-popup' @('display-popup -E "sleep 1"') 1500
    Show 'choose-tree' @('choose-tree', 'send-keys -K q') 1000
    Show 'display-message (status message)' @('display-message hello') 800
    Show 'status line: formats' @("display-message -p '#{status-format[0]}'", "display-message -p '#{E:status-format[0]}'", "display-message -p '#{T:status-format[0]}'") 800
    Show 'status line: subscription (pushed on change)' @("refresh-client -B status:%*:'#{T:status-format[0]}'", 'rename-window renamed') 2500
    Show 'pane titles (pane-border-format)' @("list-panes -F '#{pane_id} #{T:pane-border-format}'") 600
    Show 'focus and mouse flags of a pane' @("list-panes -F '#{pane_id} focus=#{pane_focus_flag} mouse=#{mouse_any_flag} alt=#{alternate_on}'") 600
    Show 'kill a pane' @('kill-pane -t %1') 800
} finally {
    if ($p -and -not $p.HasExited) { try { $p.Kill() } catch { } }
    ssh -o BatchMode=yes $h "tmux -L $name kill-server 2>/dev/null; rm -f /tmp/tmux-`$(id -u)/$name /tmp/svanterm-bench/$name.conf; true"
}
