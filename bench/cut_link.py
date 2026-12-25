#!/usr/bin/env python3
"""Cuts the link while a remote job runs, and counts what each way of calling makes of it.

The job appends its trial number to a file and takes 0.4 s. A proxy between caller and machine drops the first connection of
each trial after a random 0 to 0.8 s; later connections pass. Three callers get the same cuts:

  ssh once    runs the command and reports its exit code
  ssh retry   repeats the command until ssh returns 0
  farhand     `farhand call`

Counted per trial, against the file: ran twice; and "told wrong", when the caller's last word (done / not done) differs from what
happened. Needs Linux, sshd and ssh-keygen; everything it makes is under a temporary directory. Made for CI (bench.yml).

  bench/cut_link.py path/to/farhand [--trials 40]
"""
import argparse, json, os, random, shutil, socket, subprocess, sys, tempfile, threading, time
from pathlib import Path

JOB = "sleep 0.2; echo {n} >> {log}; sleep 0.2"


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Proxy:
    """Forwards to `port`. After `cut_next(delay)`, the next connection is reset once `delay` seconds have passed."""

    def __init__(self, port):
        self.to, self.delay = port, None
        self.server = socket.create_server(("127.0.0.1", 0))
        self.port = self.server.getsockname()[1]
        threading.Thread(target=self.accept, daemon=True).start()

    def cut_next(self, delay):
        self.delay = delay

    def accept(self):
        while True:
            a, _ = self.server.accept()
            delay, self.delay = self.delay, None
            b = socket.create_connection(("127.0.0.1", self.to))
            for x, y in ((a, b), (b, a)):
                threading.Thread(target=self.pump, args=(x, y), daemon=True).start()
            if delay is not None:
                threading.Timer(delay, self.drop, (a, b)).start()

    @staticmethod
    def drop(*ends):
        for s in ends:
            try:
                s.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass

    @staticmethod
    def pump(x, y):
        try:
            while data := x.recv(65536):
                y.sendall(data)
        except OSError:
            pass
        Proxy.drop(x, y)


def wait_port(port):
    for _ in range(100):
        try:
            return socket.create_connection(("127.0.0.1", port), 1).close()
        except OSError:
            time.sleep(0.05)
    sys.exit(f"nothing listens on {port}")


def start_sshd(tmp):
    sshd = shutil.which("sshd") or "/usr/sbin/sshd"
    for key in ("host", "user"):
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", tmp / key], check=True)
    port = free_port()
    (tmp / "sshd_config").write_text(
        f"Port {port}\nListenAddress 127.0.0.1\nHostKey {tmp}/host\nAuthorizedKeysFile {tmp}/user.pub\n"
        f"PidFile {tmp}/sshd.pid\nStrictModes no\nUsePAM no\nPasswordAuthentication no\n")
    log = open(tmp / "sshd.log", "w")
    return subprocess.Popen([sshd, "-D", "-e", "-f", tmp / "sshd_config"], stderr=log), port


def start_farhand(binary, tmp, log):
    home, port = tmp / "farhand", free_port()
    run = [binary, "--config-dir", home]
    subprocess.run([*run, "init", "box"], check=True, stdout=subprocess.DEVNULL)
    conf = home / "farhand.toml"
    conf.write_text(conf.read_text().replace("7433", str(port)))
    script = JOB.format(n="$1", log=log)
    (home / "actions/job.toml").write_text(
        f"description = 'bench'\ncommand = ['sh', '-c', '{script}', 'sh', '{{n}}']\n[input.n]\ntype = 'integer'\n")
    return subprocess.Popen([*run, "serve"], stderr=subprocess.DEVNULL), port, run


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("farhand")
    ap.add_argument("--trials", type=int, default=40)
    ap.add_argument("--seed", type=int, default=1)
    args = ap.parse_args()
    cuts = random.Random(args.seed)
    delays = [cuts.uniform(0, 0.8) for _ in range(args.trials)]
    tmp = Path(tempfile.mkdtemp(prefix="cut-link-"))
    logs = {name: tmp / f"{name}.ran" for name in ("ssh-once", "ssh-retry", "farhand")}
    sshd, ssh_port = start_sshd(tmp)
    daemon, far_port, far = start_farhand(os.path.abspath(args.farhand), tmp, logs["farhand"])
    try:
        wait_port(ssh_port), wait_port(far_port)
        ssh_proxy, far_proxy = Proxy(ssh_port), Proxy(far_port)
        client = tmp / "farhand/client.toml"
        client.write_text(client.read_text().replace("7433", str(far_proxy.port)))
        ssh = ["ssh", "-F", "/dev/null", "-i", tmp / "user", "-p", str(ssh_proxy.port), "-o", "BatchMode=yes",
               "-o", "StrictHostKeyChecking=no", "-o", f"UserKnownHostsFile={tmp}/known", "-o", "LogLevel=ERROR", "127.0.0.1"]

        def ssh_call(name, n):
            return subprocess.run([*ssh, JOB.format(n=n, log=logs[name])], capture_output=True).returncode

        assert ssh_call("ssh-once", -1) == 0, (tmp / "sshd.log").read_text()

        def once(n):
            return ssh_call("ssh-once", n) == 0

        def retry(n):
            while ssh_call("ssh-retry", n) != 0:
                pass
            return True

        def farhand(n):
            out = subprocess.run([*far, "call", "box", "job", f"n={n}"], capture_output=True, text=True)
            return out.returncode == 0 and json.loads(out.stdout)["state"] == "succeeded"

        rows = {}
        for name, call, proxy in (("ssh-once", once, ssh_proxy), ("ssh-retry", retry, ssh_proxy), ("farhand", farhand, far_proxy)):
            said, start = [], time.time()
            for n, delay in enumerate(delays):
                proxy.cut_next(delay)
                said.append(call(n))
            seconds = time.time() - start
            time.sleep(1.5)  # a job whose link was cut may still be writing
            ran = [int(x) for x in logs[name].read_text().split()]
            count = [ran.count(n) for n in range(args.trials)]
            rows[name] = {"trials": args.trials, "ran_twice": sum(c > 1 for c in count),
                          "told_wrong": sum(s != (c > 0) for s, c in zip(said, count)),
                          "never_ran": count.count(0), "seconds": round(seconds, 1)}
        print(json.dumps(rows, indent=1))
        bad = rows["farhand"]
        return bad["ran_twice"] + bad["told_wrong"] + bad["never_ran"] > 0
    finally:
        sshd.terminate(), daemon.terminate()
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
