cask "pace" do
  arch arm: "aarch64", intel: "x64"

  version "1.1.0"
  # Populate per-arch checksums from SHA256SUMS.txt when publishing to a Homebrew tap:
  # sha256 arm: "...", intel: "..."
  sha256 :no_check

  url "https://github.com/mattpjohnston/pace/releases/download/v#{version}/pace_#{version}_#{arch}.dmg"
  name "pace"
  desc "Modern AI quota pacing monitor (tray app + CLI/TUI)"
  homepage "https://github.com/mattpjohnston/pace"

  livecheck do
    url :url
    strategy :github_latest
  end

  app "pace.app"
  binary "#{appdir}/pace.app/Contents/MacOS/pace"

  zap trash: [
    "~/Library/Caches/pace",
  ]
end
