# Install with:
#   brew tap bristowbuilt/swarm-runner https://github.com/bristowbuilt/swarm-runner
#   brew trust bristowbuilt/swarm-runner
#   brew install --cask swarm-runner
#
# ponytail: the version and the two checksums are bumped by hand after each release; until then
# this installs the release before. Have .github/workflows/release.yml do it if that gets old.
cask "swarm-runner" do
  arch arm: "arm64", intel: "x86_64"

  version "0.2.1"
  sha256 arm:   "0a4587dbe5f921a694a290a0d29187c3c5d79de84209bd381c98565857b1b66e",
         intel: "da93376625f1d2d6f92cd34ffd51c603162d761b77dc35423d1696a141ad246e"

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
