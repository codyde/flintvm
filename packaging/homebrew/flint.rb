# typed: strict
# frozen_string_literal: true

# Homebrew formula for flint.
#
# This lives in the main repo so releases can update it, and is meant to be
# copied into the tap repo `codyde/homebrew-flint` as `Formula/flint.rb`.
#
#   brew install codyde/flint/flint
#
# Update url + sha256 together for each release:
#   shasum -a 256 dist/flint-<version>-darwin-arm64.tar.gz
class Flint < Formula
  desc "Linux microVMs on Apple silicon, fast enough to feel local"
  homepage "https://github.com/codyde/flint"
  url "https://github.com/codyde/flint/releases/download/v0.1.0/flint-0.1.0-darwin-arm64.tar.gz"
  sha256 "0000000000000000000000000000000000000000000000000000000000000000" # TODO: fill from the release .sha256
  license "Apache-2.0"

  depends_on arch: :arm64
  depends_on macos: :sequoia # macOS 15+: the in-kernel GICv3 API

  def install
    bin.install "bin/flint", "bin/flintd", "bin/flint-vmm"
    (share/"flint").install "share/flint/vmlinux", "share/flint/flint-agent"
    doc.install "LICENSE", "NOTICE", "README.md"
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
    # Hypervisor.framework entitlement. Re-sign flint-vmm with it, and verify.
    run "codesign",
        args: ["--force", "--sign", "-", "--entitlements",
               "{{prefix}}/flint.entitlements", "{{bin}}/flint-vmm"]
    run "codesign", args: ["--verify", "--strict", "{{bin}}/flint-vmm"]

    # The daemon and image builder look for guest assets under ~/.flint/assets.
    # Link the keg's copies unless the user already has their own.
    mkdir_p ".flint/assets", base: :home
    unless_path_exists ".flint/assets/vmlinux", base: :home do
      symlink "share/flint/vmlinux", ".flint/assets/vmlinux", source_base: :prefix, target_base: :home
    end
    unless_path_exists ".flint/assets/flint-agent", base: :home do
      symlink "share/flint/flint-agent", ".flint/assets/flint-agent", source_base: :prefix, target_base: :home
    end
  end

  def caveats
    <<~EOS
      flint runs VMs with Hypervisor.framework; it needs macOS 15 or newer on
      Apple silicon. Check this Mac with:

        flint doctor

      Guest assets are installed in #{opt_share}/flint and linked into
      ~/.flint/assets. Images are pulled from OCI registries on first use.
    EOS
  end

  test do
    assert_match(/flint \d+\.\d+\.\d+/, shell_output("#{bin}/flint --version"))
    assert_path_exists share/"flint/vmlinux"
    assert_path_exists share/"flint/flint-agent"
    assert_match "com.apple.security.hypervisor",
                 shell_output("codesign -d --entitlements - #{bin}/flint-vmm 2>&1")
    # Non-VM smoke test: the daemon starts and answers /v1/info on a temp socket.
    with_env(FLINT_DATA_DIR: testpath/"data", FLINT_SOCKET: testpath/"sock") do
      assert_match(/api v1/, shell_output("#{bin}/flint info"))
    end
  end
end
