#!/bin/sh
# Print the Homebrew formula: formula.sh <version> <folder with *.sha256>
set -eu
version=$1 dir=$2
base="https://github.com/${GITHUB_REPOSITORY:-drjzlyan/karta}/releases/download/v$version"
sum() { cut -d' ' -f1 "$dir/karta-$1.tar.gz.sha256"; }
entry() { printf '      url "%s/karta-%s.tar.gz"\n      sha256 "%s"\n' "$base" "$1" "$(sum "$1")"; }
cat <<RUBY
class Karta < Formula
  desc "Always-on personal agent you talk to on Telegram"
  homepage "https://github.com/${GITHUB_REPOSITORY:-drjzlyan/karta}"
  version "$version"
  license "MIT"

  on_macos do
    on_arm do
$(entry aarch64-apple-darwin)
    end
    on_intel do
$(entry x86_64-apple-darwin)
    end
  end

  on_linux do
    on_arm do
$(entry aarch64-unknown-linux-gnu)
    end
    on_intel do
$(entry x86_64-unknown-linux-gnu)
    end
  end

  def install
    bin.install "karta"
  end

  def caveats
    "Run \`karta onboard\` to set everything up."
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/karta --version")
  end
end
RUBY
