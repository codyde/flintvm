# typed: strict
# frozen_string_literal: true

# Homebrew formula for flintvm (formerly flint).
#
# This lives in the main repo so releases can update it, and is meant to be
# copied into the tap repo `codyde/homebrew-flint` as `Formula/flintvm.rb`
# (keep `Formula/flint.rb` as an alias or `tap_migrations` entry for 0.1 users).
#
#   brew install codyde/flint/flintvm
#
# Update url + sha256 together for each release:
#   shasum -a 256 dist/flintvm-<version>-darwin-arm64.tar.gz
class Flintvm < Formula
  desc "Linux microVMs on Apple silicon, fast enough to feel local"
  homepage "https://flintvm.buildwithcode.io/"
  url "https://github.com/codyde/flintvm/releases/download/v0.4.1/flintvm-0.4.1-darwin-arm64.tar.gz"
  sha256 "4aeb68060752317e5b0cefe334c5c9b112989b8f9e5a0d010fb668e3eb535634"
  license "Apache-2.0"

  depends_on arch: :arm64
  depends_on macos: :sequoia # macOS 15+: the in-kernel GICv3 API

  def install
    bin.install "bin/flintvm", "bin/flintvmd", "bin/flintvm-vmm"
    # 0.1 names for one minor release: a `flint` shim that prints a note, and
    # flintd / flint-vmm symlinks for existing integrations.
    bin.install "bin/flint"
    bin.install_symlink "flintvmd" => "flintd"
    bin.install_symlink "flintvm-vmm" => "flint-vmm"
    # The binaries find these at <prefix>/share/flintvm.
    (share/"flintvm").install Dir["share/flintvm/*"]
    doc.install "LICENSE", "NOTICE", "README.md", "THIRD_PARTY.md", "third_party"
    (prefix/"flint.entitlements").write <<~XML
      <?xml version="1.0" encoding="UTF-8"?>
      <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
      <plist version="1.0">
      <dict>
          <key>com.apple.security.hypervisor</key>
          <true/>
      </dict>
      </plist>
    XML
  end

  post_install_steps do
    # Homebrew ad-hoc signs binaries after relocation, which drops the
    # Hypervisor.framework entitlement. Re-sign flintvm-vmm with it, and verify.
    run "codesign",
        args: ["--force", "--sign", "-", "--entitlements",
               "{{prefix}}/flint.entitlements", "{{bin}}/flintvm-vmm"]
    run "codesign", args: ["--verify", "--strict", "{{bin}}/flintvm-vmm"]
  end

  def caveats
    <<~EOS
      flint is now flintvm. flintvm runs VMs with Hypervisor.framework; it needs
      macOS 15 or newer on Apple silicon. Check this Mac with:

        flintvm doctor

      The first flintvm command moves a flint 0.1 store from ~/.flint to
      ~/.flintvm. The `flint`, `flintd` and `flint-vmm` names keep working
      for now.
    EOS
  end

  test do
    assert_match(/flintvm \d+\.\d+\.\d+/, shell_output("#{bin}/flintvm --version"))
    assert_path_exists share/"flintvm/vmlinux"
    assert_path_exists share/"flintvm/flint-agent"
    assert_match "com.apple.security.hypervisor",
                 shell_output("codesign -d --entitlements - #{bin}/flintvm-vmm 2>&1")
    # Non-VM smoke test: the daemon starts and answers /v1/info on a temp socket.
    with_env(FLINTVM_DATA_DIR: testpath/"data", FLINTVM_SOCKET: testpath/"sock") do
      assert_match(/api v1/, shell_output("#{bin}/flintvm info"))
    end
  end
end
