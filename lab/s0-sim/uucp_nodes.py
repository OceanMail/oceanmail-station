# SPDX-License-Identifier: AGPL-3.0-only
"""Isolated Taylor UUCP + HERMES uucpd nodes for S0 (arm C1).

Each node runs in its own IPC + mount namespace (like the Phase 1 lab
containers): /etc/uucp, /var/spool/uucp, /var/spool/uucppublic, /var/log/uucp
and /var/lock are bind-mounted from the node's run directory, so several UUCP
nodes and several uucpd shared-memory segments coexist on one host.

Mail objects travel as `uux -r - 'path!omsink'` with the message on stdin,
which is the same shape HERMES uuxcomp uses (uux to a remote mail command);
omsink is a lab-only stand-in for crmail that decompresses and stores the
message in the node's inbox. uuxcomp itself is NOT run (see README).

Needs root (namespaces, bind mounts) and the pinned uucp fork installed.
"""
import os
import pwd
import shutil
import subprocess
import time

UPSTREAM = os.path.realpath(os.environ.get("S0_UPSTREAM", os.path.expanduser("~/s0-upstream")))  # setup.sh
UUCPD = os.environ.get("S0_UUCPD", os.path.join(UPSTREAM, "hermes-net", "uucpd", "uucpd"))
UUPORT = os.environ.get("S0_UUPORT", os.path.join(UPSTREAM, "hermes-net", "uucpd", "uuport"))

OMSINK = r"""#!/usr/bin/python3
# Lab-only stand-in for crmail: xz-decompress stdin and store it by hash.
import hashlib, lzma, os, sys, time
data = sys.stdin.buffer.read()
try:
    msg = lzma.decompress(data)
except lzma.LZMAError:
    msg = data
inbox = os.environ.get("S0_INBOX") or "%(inbox)s"
h = hashlib.sha256(msg).hexdigest()
tmp = os.path.join(inbox, ".tmp-" + h)
with open(tmp, "wb") as f:
    f.write(msg)
os.chmod(tmp, 0o666)
os.rename(tmp, os.path.join(inbox, h + ".eml"))
with open(os.path.join(inbox, "arrivals.log"), "a") as f:
    f.write("%%.3f %%s %%d\n" %% (time.time(), h, len(msg)))
"""


class UucpNode:
    def __init__(self, run_dir, name, tnc_port, neighbours, transport="hf", tcp_ports=None):
        self.name = name
        self.dir = os.path.join(run_dir, "uucp-%s" % name)
        self.tnc_port = tnc_port
        self.neighbours = neighbours
        self.transport = transport      # "hf" (uucpd/Mercury) or "tcp" (loopback chain)
        self.tcp_ports = tcp_ports or {}
        self.pid = None
        self.proc = None
        self.inbox = os.path.join(self.dir, "inbox")

    def _w(self, rel, text, mode=0o644):
        p = os.path.join(self.dir, rel)
        with open(p, "w") as f:
            f.write(text)
        os.chmod(p, mode)

    def setup(self):
        uu = pwd.getpwnam("uucp")
        for d in ("etc", "spool", "public", "log", "lock", "inbox", "bin", "evidence"):
            os.makedirs(os.path.join(self.dir, d), exist_ok=True)
        for d in ("spool", "public", "log", "lock", "inbox", "evidence"):
            os.chown(os.path.join(self.dir, d), uu.pw_uid, uu.pw_gid)
            os.chmod(os.path.join(self.dir, d), 0o777 if d in ("inbox", "evidence", "lock") else 0o755)
        self._w("bin/omsink", OMSINK % {"inbox": self.inbox}, 0o755)
        self._w("etc/config", "nodename %s\nmax-uuxqts 1\n" % self.name)
        if self.transport == "hf":
            self._w("etc/port", "port HFP\ntype pipe\ncommand %s -c \\Z -e %s/evidence/uuport.log\n"
                    % (UUPORT, self.dir))
        else:
            self._w("etc/port", "port TCP\ntype tcp\n")
        sys_txt = ("protocol %s\n" % ("y" if self.transport == "hf" else "i") +
                   ("protocol-parameter y packet-size 512\nprotocol-parameter y timeout 540\n"
                    if self.transport == "hf" else "") +
                   "chat-timeout 200\n\n")
        for nb in self.neighbours:
            sys_txt += ("system %s\ncall-login *\ncall-password *\ntime any\n" % nb)
            if self.transport == "hf":
                sys_txt += "port HFP\nchat \"\" \\r\n"
            else:
                sys_txt += ("port type tcp\nport service %d\naddress 127.0.0.1\nchat \"\"\n"
                            % self.tcp_ports[nb])
            sys_txt += ("commands omsink\ncommand-path %s/bin /usr/bin /usr/sbin\n"
                        "forward ANY\nlocal-send /\nremote-send ~\nlocal-receive ~\nremote-receive ~\n\n"
                        % self.dir)
        self._w("etc/sys", sys_txt)
        self._w("etc/passwd", "".join("%s %s\n" % (nb, nb) for nb in self.neighbours))

    def _ns_script(self, cmd):
        mounts = [("etc", "/etc/uucp"), ("spool", "/var/spool/uucp"), ("public", "/var/spool/uucppublic"),
                  ("log", "/var/log/uucp"), ("lock", "/var/lock")]
        s = "set -e\nmount --make-rprivate /\n"
        for src, dst in mounts:
            s += "mount --bind %s/%s %s\n" % (self.dir, src, dst)
        # Host-view pid of this shell (procfs is still the host's here), then a
        # private /proc so that uucpd's "killall uucico" sees only this node,
        # as on a real one-Station host.
        s += "cut -d' ' -f4 /proc/self/stat > %s/ns.pid\n" % self.dir
        s += "mount -t proc proc /proc\nexec %s\n" % cmd
        return s

    def start(self):
        if self.transport == "hf":
            cmd = "%s -a 127.0.0.1 -p %d -r vara -o none -c %s" % (UUCPD, self.tnc_port, self.name)
        else:
            cmd = "sleep infinity"
        logf = open(os.path.join(self.dir, "evidence", "uucpd.log"), "w")
        self.proc = subprocess.Popen(["unshare", "--ipc", "--mount", "--pid", "--fork", "bash", "-c", self._ns_script(cmd)],
                                     stdout=logf, stderr=subprocess.STDOUT, start_new_session=True)
        for _ in range(100):
            try:
                self.pid = int(open(os.path.join(self.dir, "ns.pid")).read())
                break
            except (OSError, ValueError):
                time.sleep(0.05)
        if self.pid is None:
            raise RuntimeError("node %s namespace did not start" % self.name)

    def run(self, args, stdin=None, timeout=None, env=None):
        return subprocess.run(["nsenter", "-t", str(self.pid), "-m", "-i", "-p", "--"] + args,
                              input=stdin, capture_output=True, timeout=timeout, env=env)

    def popen(self, args, logpath):
        return subprocess.Popen(["nsenter", "-t", str(self.pid), "-m", "-i", "-p", "--"] + args,
                                stdout=open(logpath, "w"), stderr=subprocess.STDOUT, start_new_session=True)

    def queue(self, path, payload):
        r = self.run(["/usr/bin/uux", "-r", "-z", "-", "%s!omsink" % path], stdin=payload, timeout=30)
        if r.returncode != 0:
            raise RuntimeError("uux failed on %s: %s" % (self.name, r.stderr.decode(errors="replace")))

    def jobs(self):
        r = self.run(["/usr/bin/uustat", "-a"], timeout=30)
        return [l for l in r.stdout.decode(errors="replace").splitlines() if l.strip()]

    def call(self, peer, timeout, logpath):
        t0 = time.time()
        try:
            r = self.run(["/usr/sbin/uucico", "-D", "-S", peer], timeout=timeout)
            rc = r.returncode
            out = r.stdout + r.stderr
        except subprocess.TimeoutExpired as e:
            rc = "timeout"
            out = (e.stdout or b"") + (e.stderr or b"")
            self.kill_own_uucico()
        with open(logpath, "wb") as f:
            f.write(out)
        return rc, time.time() - t0

    def kill_own_uucico(self):
        """SIGKILL uucico processes in this node's mount namespace only.

        Nodes share the host PID namespace, so a plain pkill would also end
        the sessions of every other node and every parallel run.
        """
        try:
            mine = os.readlink("/proc/%d/ns/mnt" % self.pid)
        except OSError:
            return
        for d in os.listdir("/proc"):
            if not d.isdigit():
                continue
            try:
                if open("/proc/%s/comm" % d).read().strip() != "uucico":
                    continue
                if os.readlink("/proc/%s/ns/mnt" % d) == mine:
                    os.kill(int(d), 9)
            except OSError:
                pass

    def busy(self):
        """True while a uucico of this node holds a system lock."""
        d = os.path.join(self.dir, "lock")
        return any(f.startswith("LCK..") for f in os.listdir(d))

    def run_uuxqt(self):
        return self.run(["/usr/sbin/uuxqt"], timeout=120).returncode

    def arrivals(self):
        p = os.path.join(self.inbox, "arrivals.log")
        if not os.path.exists(p):
            return []
        return [l.split() for l in open(p).read().splitlines() if l.strip()]

    def stop(self):
        if self.proc:
            try:
                os.killpg(self.proc.pid, 9)
            except ProcessLookupError:
                pass
            if self.pid:
                subprocess.run(["kill", "-9", str(self.pid)], capture_output=True)
            self.proc.wait(timeout=5)

    def copy_logs(self):
        for f in os.listdir(os.path.join(self.dir, "log")):
            src = os.path.join(self.dir, "log", f)
            if os.path.isfile(src):
                shutil.copy(src, os.path.join(self.dir, "evidence", "uucp-" + f))
