//! What runs inside the capsule.
//!
//! Capsulate's exec runs a command as the capsule's exec user (root on a headless capsule) and, on a
//! timeout, leaves the command running. MagicMtn expects a bounded command in `/workspace` as the
//! sandbox user, killed with its process group at the timeout, with its output capped. A short
//! Python wrapper gives those semantics inside the capsule; MagicMtn's sandbox images carry
//! Python 3 for their own agent.
use base64::Engine;
use serde::Deserialize;

/// Runs one command. argv: base64 JSON argv, timeout ms, output cap in bytes, user ("" for the
/// exec user), working directory. Prints one JSON line with the result.
pub const EXEC_SCRIPT: &str = r#"import base64,json,os,pwd,selectors,signal,subprocess,sys,time
argv=json.loads(base64.b64decode(sys.argv[1]).decode())
timeout=int(sys.argv[2])/1000.0; limit=int(sys.argv[3]); user=sys.argv[4]; cwd=sys.argv[5]
env=dict(os.environ)
try:
    for line in open('/etc/environment',encoding='utf-8'):
        line=line.strip()
        if line and not line.startswith('#') and '=' in line:
            k,v=line.split('=',1); env[k.strip()]=v.strip().strip('"').strip("'")
except OSError:
    pass
env.setdefault('PATH','/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin')
kw={}
try:
    me=pwd.getpwuid(os.geteuid()).pw_name
except KeyError:
    me=''
if user and user!=me:
    p=pwd.getpwnam(user)
    kw=dict(user=p.pw_uid,group=p.pw_gid,extra_groups=os.getgrouplist(user,p.pw_gid))
    env.update(HOME=p.pw_dir,USER=user,LOGNAME=user)
start=time.monotonic()
def ms():
    return int((time.monotonic()-start)*1000)
try:
    proc=subprocess.Popen(argv,stdin=subprocess.DEVNULL,stdout=subprocess.PIPE,stderr=subprocess.PIPE,start_new_session=True,cwd=cwd,env=env,**kw)
except OSError as e:
    print(json.dumps({'stdout':'','stderr':(e.strerror or 'could not start the command')[:limit],'exit_code':126 if isinstance(e,PermissionError) else 127,'elapsed_ms':ms(),'timed_out':False,'truncated':False}))
    sys.exit(0)
sel=selectors.DefaultSelector()
sel.register(proc.stdout,selectors.EVENT_READ,'stdout')
sel.register(proc.stderr,selectors.EVENT_READ,'stderr')
kept={'stdout':bytearray(),'stderr':bytearray()}; truncated=False; timed_out=False
while sel.get_map():
    left=timeout-(time.monotonic()-start)
    if left<=0:
        timed_out=True; break
    for key,_ in sel.select(min(left,0.1)):
        chunk=os.read(key.fd,65536)
        if not chunk:
            sel.unregister(key.fileobj); continue
        out=kept[key.data]; room=max(0,limit-len(out))
        out.extend(chunk[:room]); truncated=truncated or len(chunk)>room
code=None
if not timed_out:
    try:
        code=proc.wait(timeout=max(0.0,timeout-(time.monotonic()-start)))
    except subprocess.TimeoutExpired:
        timed_out=True
if timed_out:
    try:
        os.killpg(proc.pid,signal.SIGKILL)
    except ProcessLookupError:
        pass
    proc.wait()
def text(b):
    return bytes(b).decode('utf-8','replace').encode('utf-8')[:limit].decode('utf-8','ignore')
print(json.dumps({'stdout':text(kept['stdout']),'stderr':text(kept['stderr']),'exit_code':None if timed_out else code,'elapsed_ms':ms(),'timed_out':timed_out,'truncated':truncated},separators=(',',':')))
"#;

/// Checks a new capsule against MagicMtn's sandbox rules and reports its shape. argv: user ("" for
/// the exec user), working directory, "1" to create a missing user and working directory. Only root
/// creates a user; MagicMtn's `sandbox` user gets uid and gid 10001, as in MagicMtn's own images.
pub const PROBE_SCRIPT: &str = r#"import grp,json,os,pwd,subprocess,sys
user=sys.argv[1]; cwd=sys.argv[2]; prepare=sys.argv[3]=='1'; root=os.geteuid()==0
r={'user':True,'prepared':[]}
def run(argv):
    try:
        return subprocess.run(argv,stdin=subprocess.DEVNULL,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL,timeout=30).returncode==0
    except Exception:
        return False
try:
    me=pwd.getpwuid(os.geteuid()).pw_name
except KeyError:
    me=''
p=None
if user and user!=me:
    try:
        p=pwd.getpwnam(user)
    except KeyError:
        if prepare and root:
            if user=='sandbox':
                try:
                    grp.getgrnam(user)
                except KeyError:
                    run(['groupadd','--gid','10001',user])
                run(['useradd','--uid','10001','--gid',user,'--create-home','--shell','/bin/bash',user])
            else:
                run(['useradd','--user-group','--create-home','--shell','/bin/bash',user])
            try:
                p=pwd.getpwnam(user); r['prepared'].append('user')
            except KeyError:
                pass
    if p is None:
        r['user']=False
kw={}
if p is not None:
    kw=dict(user=p.pw_uid,group=p.pw_gid,extra_groups=os.getgrouplist(p.pw_name,p.pw_gid))
if r['user'] and prepare and (root or p is None) and not os.path.lexists(cwd):
    try:
        os.makedirs(cwd,mode=0o755)
        if p is not None:
            os.chown(cwd,p.pw_uid,p.pw_gid)
        r['prepared'].append('workdir')
    except OSError:
        pass
w=False
if r['user'] and os.path.isdir(cwd):
    try:
        w=subprocess.run([sys.executable,'-c','import os,sys;sys.exit(0 if os.access(sys.argv[1],os.W_OK|os.X_OK) else 1)',cwd],timeout=10,**kw).returncode==0
    except Exception:
        w=False
r['workdir']=w
r['agent']=os.access('/usr/local/bin/magicmtn-sandbox-agent',os.X_OK)
r['vcpu']=os.cpu_count() or 0
m=0
try:
    for line in open('/proc/meminfo'):
        if line.startswith('MemTotal:'):
            m=int(line.split()[1]); break
except OSError:
    pass
r['mem_kib']=m
try:
    s=os.statvfs(cwd if w else '/'); r['disk_bytes']=s.f_blocks*s.f_frsize
except OSError:
    r['disk_bytes']=0
print(json.dumps(r,separators=(',',':')))
"#;

pub fn exec_argv(
    command: &str,
    args: &[String],
    timeout_ms: u64,
    max_output_bytes: usize,
    user: &str,
    workdir: &str,
) -> Vec<String> {
    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push(command.to_owned());
    argv.extend(args.iter().cloned());
    let payload = base64::engine::general_purpose::STANDARD
        .encode(serde_json::to_vec(&argv).expect("argv serializes"));
    vec![
        "python3".into(),
        "-c".into(),
        EXEC_SCRIPT.into(),
        payload,
        timeout_ms.to_string(),
        max_output_bytes.to_string(),
        user.into(),
        workdir.into(),
    ]
}

pub fn probe_argv(user: &str, workdir: &str, prepare: bool) -> Vec<String> {
    vec![
        "python3".into(),
        "-c".into(),
        PROBE_SCRIPT.into(),
        user.into(),
        workdir.into(),
        if prepare { "1" } else { "0" }.into(),
    ]
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Probe {
    pub user: bool,
    pub workdir: bool,
    pub agent: bool,
    pub vcpu: u32,
    pub mem_kib: u64,
    pub disk_bytes: u64,
    /// What the probe created: `user`, `workdir`.
    #[serde(default)]
    pub prepared: Vec<String>,
}

/// The last non-empty line of a wrapper's stdout, as JSON.
pub fn last_json_line<T: serde::de::DeserializeOwned>(stdout: &str) -> Option<T> {
    stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .and_then(|line| serde_json::from_str(line).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn python() -> Option<&'static str> {
        Command::new("python3")
            .arg("--version")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|_| "python3")
    }

    fn run(argv: &[String]) -> String {
        let output = Command::new(&argv[0]).args(&argv[1..]).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    #[test]
    fn the_exec_wrapper_bounds_time_and_output() {
        if python().is_none() {
            eprintln!("python3 missing: skipped");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_str().unwrap();
        let ok: magicmtn_sdk::ExecResult = last_json_line(&run(&exec_argv(
            "/bin/sh",
            &[
                "-c".into(),
                "pwd; printf 'é%.0s' $(seq 1 50) >&2; exit 3".into(),
            ],
            5000,
            16,
            "",
            cwd,
        )))
        .unwrap();
        assert_eq!(ok.exit_code, Some(3));
        assert!(!ok.timed_out);
        assert!(ok.truncated);
        assert!(ok.stdout.len() <= 16 && ok.stdout.starts_with('/'));
        assert!(ok.stderr.len() <= 16 && ok.stderr.chars().all(|c| c == 'é'));

        let started = std::time::Instant::now();
        let slow: magicmtn_sdk::ExecResult = last_json_line(&run(&exec_argv(
            "/bin/sh",
            &["-c".into(), "echo begun; sleep 30 & sleep 30".into()],
            400,
            1024,
            "",
            cwd,
        )))
        .unwrap();
        assert!(slow.timed_out);
        assert_eq!(slow.exit_code, None);
        assert_eq!(slow.stdout, "begun\n");
        assert!(started.elapsed() < std::time::Duration::from_secs(10));

        // A command that closes stdout and stderr and keeps running is still ended at its timeout,
        // and the time it took is not reported as success.
        let started = std::time::Instant::now();
        let quiet: magicmtn_sdk::ExecResult = last_json_line(&run(&exec_argv(
            "/bin/sh",
            &["-c".into(), "echo begun; exec >&- 2>&-; sleep 30".into()],
            400,
            1024,
            "",
            cwd,
        )))
        .unwrap();
        assert!(quiet.timed_out);
        assert_eq!(quiet.exit_code, None);
        assert_eq!(quiet.stdout, "begun\n");
        assert!(started.elapsed() < std::time::Duration::from_secs(10));

        let missing: magicmtn_sdk::ExecResult =
            last_json_line(&run(&exec_argv("/no/such/program", &[], 1000, 64, "", cwd))).unwrap();
        assert_eq!(missing.exit_code, Some(127));
    }

    #[test]
    fn the_probe_reports_rules_and_shape() {
        if python().is_none() {
            eprintln!("python3 missing: skipped");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let probe: Probe =
            last_json_line(&run(&probe_argv("", dir.path().to_str().unwrap(), false))).unwrap();
        assert!(probe.user && probe.workdir && probe.prepared.is_empty());
        assert!(probe.vcpu > 0 && probe.disk_bytes > 0);
        // The probe runs in a Linux capsule and reads memory from /proc/meminfo, which only a
        // Linux host has: on macOS it answers 0, as it would in a guest without /proc.
        if cfg!(target_os = "linux") {
            assert!(probe.mem_kib > 0);
        } else {
            assert_eq!(probe.mem_kib, 0);
        }
        let nobody: Probe =
            last_json_line(&run(&probe_argv("no-such-user-x", "/tmp", false))).unwrap();
        assert!(!nobody.user && !nobody.workdir);
    }

    #[test]
    fn the_probe_creates_a_missing_working_directory_only_when_asked() {
        if python().is_none() {
            eprintln!("python3 missing: skipped");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let path = workspace.to_str().unwrap();
        let left: Probe = last_json_line(&run(&probe_argv("", path, false))).unwrap();
        assert!(left.user && !left.workdir && !workspace.exists());
        let made: Probe = last_json_line(&run(&probe_argv("", path, true))).unwrap();
        assert!(made.workdir && workspace.is_dir());
        assert_eq!(made.prepared, ["workdir"]);
        let again: Probe = last_json_line(&run(&probe_argv("", path, true))).unwrap();
        assert!(again.workdir && again.prepared.is_empty());
    }
}
