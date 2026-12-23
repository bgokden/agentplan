#!/usr/bin/env bash
# Prints a Homebrew formula for a release.
# Usage: homebrew.sh <owner/repo> <tag> <directory with the .tar.gz files>
set -euo pipefail
repo=$1 tag=$2 dir=$3

source_for() {
  local file="agentplan-$1.tar.gz" sum
  sum=$(shasum -a 256 "$dir/$file" | cut -d' ' -f1)
  printf '      url "https://github.com/%s/releases/download/%s/%s"\n      sha256 "%s"\n' "$repo" "$tag" "$file" "$sum"
}

arm_mac=$(source_for aarch64-apple-darwin)
intel_mac=$(source_for x86_64-apple-darwin)
arm_linux=$(source_for aarch64-unknown-linux-gnu)
intel_linux=$(source_for x86_64-unknown-linux-gnu)

cat <<EOF
class Agentplan < Formula
  desc "Persistent, visual planning workspace for any AI agent"
  homepage "https://github.com/$repo"
  version "${tag#v}"
  license any_of: ["MIT", "Apache-2.0"]

  on_macos do
    on_arm do
$arm_mac
    end
    on_intel do
$intel_mac
    end
  end

  on_linux do
    on_arm do
$arm_linux
    end
    on_intel do
$intel_linux
    end
  end

  def install
    bin.install "agentplan"
  end

  service do
    run [opt_bin/"agentplan", "start", "--no-open"]
    keep_alive successful_exit: false
    log_path var/"log/agentplan.log"
    error_log_path var/"log/agentplan.log"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/agentplan --version")
  end
end
EOF
