{ pkgs, module }:
let
  serviceProbe = pkgs.writeShellApplication {
    name = "auxide-service-probe";
    runtimeInputs = [ pkgs.coreutils ];
    text = ''
      [[ "$#" == 3 && "$1" == --config && "$3" == run ]]
      [[ "$(cat "$2")" == fixture-config ]]
      [[ "$(cat "$CREDENTIALS_DIRECTORY/discord-token")" == fixture-token ]]
      [[ "$EUID" != 0 ]]
      [[ -w "$RUNTIME_DIRECTORY" && -w "$CACHE_DIRECTORY" ]]
      [[ ! -r /var/lib/auxide/config.toml ]]
      [[ ! -w /etc/passwd ]]
      trap 'touch "$CACHE_DIRECTORY/stopped"; exit 0' TERM
      printf '%s\n' "$EUID" > "$RUNTIME_DIRECTORY/ready"
      # systemd can signal sleep before Bash. Waiting without a PID keeps
      # sleep's exit status (143) from triggering errexit before the TERM trap.
      while true; do sleep 1 & wait; done
    '';
  };
in
pkgs.testers.runNixOSTest {
  name = "auxide-service";

  nodes.machine = {
    imports = [ module ];
    services.auxide = {
      enable = true;
      package = serviceProbe;
      credentialFile = "/var/lib/auxide-secrets/bot.cred";
      poTokenProvider.port = 14416;
    };
    virtualisation.memorySize = 1024;
  };

  testScript = ''
    import shlex

    machine.start()
    machine.wait_for_unit("multi-user.target")

    with subtest("the native provider runs unprivileged on the configured loopback port"):
        machine.wait_for_unit("auxide-pot-provider.service")
        machine.wait_until_succeeds("curl -fsS http://127.0.0.1:14416/ping")
        listeners = machine.succeed("ss -H -lnt 'sport = :14416' | awk '{print $4}'")
        assert listeners.split() == ["127.0.0.1:14416"], listeners
        pid = machine.succeed("systemctl show auxide-pot-provider -p MainPID --value").strip()
        uid = machine.succeed(f"stat -c %u /proc/{int(pid)}").strip()
        assert uid not in ("0", machine.succeed("id -u auxide").strip())

    with subtest("missing credentials prevent startup"):
        machine.wait_until_succeeds(
            "test $(systemctl show auxide.service -p ExecMainStatus --value) = 243"
        )
        machine.fail("test -e /run/auxide/ready")
        machine.fail("auxide-credential status")
        machine.fail("auxide-credential rotate")
        machine.succeed("systemctl stop auxide.service")

    with subtest("host-encrypted credentials reach the unprivileged service"):
        machine.succeed("printf fixture-config > /var/lib/auxide/config.toml")
        machine.succeed("chmod 600 /var/lib/auxide/config.toml")
        machine.succeed("install -d -m 0700 /var/lib/auxide-secrets")
        machine.succeed(
            "printf fixture-token | systemd-creds encrypt --with-key=host "
            "--name=discord-token - /var/lib/auxide-secrets/bot.cred"
        )
        machine.succeed("chmod 600 /var/lib/auxide-secrets/bot.cred")
        status = machine.succeed("auxide-credential status")
        assert "root:root 600 /var/lib/auxide-secrets/bot.cred" in status, status
        machine.fail("test -e /var/lib/auxide/discord-token")
        machine.fail("auxide-credential set")
        machine.succeed("systemctl reset-failed auxide.service; systemctl start auxide.service")
        machine.wait_for_unit("auxide.service")
        machine.wait_for_file("/run/auxide/ready")
        uid = machine.succeed("id -u auxide").strip()
        assert machine.succeed("cat /run/auxide/ready").strip() == uid
        for path in ["/run/auxide", "/var/cache/auxide"]:
            assert machine.succeed(f"stat -c '%U:%G %a' {path}").strip() == "auxide:auxide 700"
        assert machine.succeed("stat -c '%U:%G %a' /var/lib/auxide").strip() == "root:root 700"
        machine.fail("su -s /bin/sh nobody -c 'cat /var/lib/auxide-secrets/bot.cred'")
        machine.fail("su -s /bin/sh nobody -c 'auxide-credential status'")

    with subtest("invalid rotations preserve the encrypted credential"):
        def rotate(prompt: str) -> str:
            script = (
                "function systemd-ask-password() { " + prompt + "; }; "
                "export -f systemd-ask-password; auxide-credential rotate"
            )
            return "bash -c " + shlex.quote(script)

        checksum = "sha256sum /var/lib/auxide-secrets/bot.cred"
        before = machine.succeed(checksum)
        for prompt in ["true", "printf '   '", "printf '%04097d' 1"]:
            machine.fail(rotate(prompt))
            assert machine.succeed(checksum) == before
        machine.succeed(rotate("printf fixture-token"))
        machine.succeed("auxide-credential status")

    with subtest("the provider recovers independently of the bot"):
        bot_pid = machine.succeed("systemctl show auxide -p MainPID --value")
        machine.succeed("systemctl kill -s KILL auxide-pot-provider.service")
        machine.wait_until_succeeds("curl -fsS http://127.0.0.1:14416/ping")
        assert int(machine.succeed("systemctl show auxide-pot-provider -p NRestarts --value")) >= 1
        machine.succeed("systemctl stop auxide-pot-provider.service")
        machine.succeed("systemctl is-active auxide.service")
        assert machine.succeed("systemctl show auxide -p MainPID --value") == bot_pid
        machine.succeed("systemctl start auxide-pot-provider.service")

    with subtest("a crashed process is restarted"):
        old_pid = machine.succeed("systemctl show auxide.service -p MainPID --value").strip()
        machine.succeed("rm /run/auxide/ready")
        machine.succeed(f"kill -KILL {old_pid}")
        machine.wait_until_succeeds(
            "pid=$(systemctl show auxide.service -p MainPID --value); "
            f"test \"$pid\" != 0 && test \"$pid\" != {shlex.quote(old_pid)}"
        )
        machine.wait_for_file("/run/auxide/ready")
        assert int(machine.succeed("systemctl show auxide.service -p NRestarts --value")) >= 1

    with subtest("stopping the service cleans runtime data and retains cache data"):
        machine.succeed("systemctl stop auxide.service")
        machine.succeed("test -f /var/cache/auxide/stopped")
        machine.fail("test -e /run/auxide")
        assert machine.succeed("systemctl show auxide.service -p ActiveState --value").strip() == "inactive"

    with subtest("corrupt credentials prevent startup and can be replaced"):
        machine.succeed("cp /var/lib/auxide-secrets/bot.cred /var/lib/auxide/token-backup")
        machine.succeed("printf invalid > /var/lib/auxide-secrets/bot.cred")
        machine.fail("auxide-credential status")
        machine.succeed("systemctl start auxide.service")
        machine.wait_until_succeeds(
            "test $(systemctl show auxide.service -p ExecMainStatus --value) = 243"
        )
        machine.fail("test -e /run/auxide/ready")
        machine.succeed("systemctl stop auxide.service")
        machine.succeed("mv /var/lib/auxide/token-backup /var/lib/auxide-secrets/bot.cred")
        machine.succeed("systemctl reset-failed auxide.service; systemctl start auxide.service")
        machine.wait_for_file("/run/auxide/ready")
        machine.succeed("systemctl stop auxide.service")
        logs = machine.succeed("journalctl -u auxide.service --no-pager")
        assert "fixture-token" not in logs
  '';
}
