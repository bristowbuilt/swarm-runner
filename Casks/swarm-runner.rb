# Install with:
#   brew tap bristowbuilt/swarm-runner https://github.com/bristowbuilt/swarm-runner
#   brew trust bristowbuilt/swarm-runner
#   brew install --cask swarm-runner
#
# ponytail: the version and the two checksums are bumped by hand after each release; until then
# this installs the release before. Have .github/workflows/release.yml do it if that gets old.
cask "swarm-runner" do
  arch arm: "arm64", intel: "x86_64"

  version "0.2.0"
  sha256 arm:   "7d2676f4204c31a9fa19eed90ed922e44ef7cebdc25b2be5d02535b187c00a95",
         intel: "a4181f2ff8c92c2501f8fdd2595bd8ab83f9b4712df90dade0f0c113349f617d"

  url "https://github.com/bristowbuilt/swarm-runner/releases/download/v#{version}/Swarm-Runner-#{version}-#{arch}.dmg"
  name "Swarm Runner"
  desc "Team of AI coding agents on a shared board, with a local web Hub"
  homepage "https://github.com/bristowbuilt/swarm-runner"

  livecheck do
    url :url
    strategy :github_latest
  end

  depends_on macos: :big_sur

  app "Swarm Runner.app"
  # The app's program is the command-line tool too (it opens the window only when run bare).
  binary "#{appdir}/Swarm Runner.app/Contents/MacOS/swarm-runner-desktop", target: "swarm-runner"

  zap trash: [
    "~/.swarm-runner",
    "~/Library/Application Support/com.swarmrunner.desktop",
    "~/Library/Caches/com.swarmrunner.desktop",
    "~/Library/LaunchAgents/dev.swarm-runner.hub.plist",
    "~/Library/Preferences/com.swarmrunner.desktop.plist",
    "~/Library/Saved Application State/com.swarmrunner.desktop.savedState",
  ]
end
