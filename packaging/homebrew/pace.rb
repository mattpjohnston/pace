cask "pace" do
  arch arm: "aarch64", intel: "x64"

  version "1.1.0"
  # Populated with per-arch hashes from SHA256SUMS.txt by packaging/homebrew/render-tap.py.
  sha256 :no_check

  url "https://github.com/mattpjohnston/pace/releases/download/v#{version}/pace_#{version}_#{arch}.dmg"
  name "pace"
  desc "Modern AI quota pacing monitor (tray app + CLI/TUI)"
  homepage "https://github.com/mattpjohnston/pace"

  livecheck do
    url :url
    strategy :github_latest
  end

  conflicts_with formula: "pace"

  app "pace.app"
  binary "#{appdir}/pace.app/Contents/MacOS/pace"

  caveats <<~EOS
    macOS builds are currently unsigned. Before the first launch, clear Gatekeeper quarantine:
      xattr -cr #{appdir}/pace.app
  EOS

  zap trash: [
    "~/.cache/pace",
  ]
end
