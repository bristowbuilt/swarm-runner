# Template: the two checksums below are filled in when the first release is published.
cask "swarm-runner" do
  arch arm: "arm64", intel: "x86_64"

  version "0.1.0"
  sha256 arm:   "REPLACE_WITH_ARM64_DMG_SHA256",
         intel: "REPLACE_WITH_X86_64_DMG_SHA256"

  url "https://github.com/bristowbuilt/swarm-runner/releases/download/v#{version}/Swarm-Runner-#{version}-#{arch}.dmg",
      verified: "github.com/bristowbuilt/swarm-runner/"
  name "Swarm Runner"
  desc "Standalone multi-repo AI agent swarm hub with Proof-Driven Development"
  homepage "https://github.com/bristowbuilt/swarm-runner"

  livecheck do
    url :url
    strategy :github_latest
  end

  depends_on macos: ">= :big_sur"

  app "Swarm Runner.app"

  zap trash: [
    "~/.swarm-runner",
    "~/Library/Application Support/com.swarmrunner.desktop",
    "~/Library/Caches/com.swarmrunner.desktop",
    "~/Library/LaunchAgents/dev.swarm-runner.hub.plist",
    "~/Library/Preferences/com.swarmrunner.desktop.plist",
    "~/Library/Saved Application State/com.swarmrunner.desktop.savedState",
  ]
end
