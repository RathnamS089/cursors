# Build Halo.app: the Rust core (cargo) linked into the Objective-C shell (clang).
# Needs rustup's cargo (Homebrew's cargo on this Mac is broken) and the Command Line Tools.
CARGO ?= $(HOME)/.cargo/bin/cargo
APP := build/Halo.app
CORE := target/release/libfixcore.a
# Sign with a real identity when there is one, so macOS keeps Screen Recording and Accessibility
# across rebuilds (an ad-hoc signature changes with every build and loses them). Override with
# SIGN_ID=... ; "-" signs ad hoc.
SIGN_ID ?= $(shell security find-identity -v -p codesigning 2>/dev/null | grep -m1 -E '"(Apple Development|Developer ID Application|Halo Dev)' | awk '{print $$2}')
FRAMEWORKS := -framework Cocoa -framework QuartzCore -framework Speech -framework AVFoundation -framework Carbon

.PHONY: app core install run test clean snapshot check

app: $(APP)

core:
	$(CARGO) build --release

$(APP): core shell/trio.m shell/fixcore.h shell/cursors.h shell/Info.plist
	mkdir -p "$(APP)/Contents/MacOS" "$(APP)/Contents/Resources"
	clang -O2 -fobjc-arc -Wall -mmacosx-version-min=14.0 shell/trio.m $(CORE) $(FRAMEWORKS) -o "$(APP)/Contents/MacOS/Halo"
	cp shell/Info.plist "$(APP)/Contents/Info.plist"
	[ ! -f shell/AppIcon.icns ] || cp shell/AppIcon.icns "$(APP)/Contents/Resources/"
	codesign --force --sign "$(if $(SIGN_ID),$(SIGN_ID),-)" "$(APP)"

install: app
	mkdir -p "$(HOME)/Applications"
	rm -rf "$(HOME)/Applications/Halo.app"
	cp -R "$(APP)" "$(HOME)/Applications/"

run: install
	open "$(HOME)/Applications/Halo.app"

# Offscreen layout check: builds the panel with made-up data in each mode and writes PNGs.
# Starts no agents, no screen capture, no microphone or speech.
SHOTS ?= $(HOME)/Agent-dock/fix-this-shots
# Replays the real Codex, Gemini and Claude logs on this Mac (counts only; nothing is copied).
realtest:
	~/.cargo/bin/cargo test --release realtest -- --ignored --nocapture --test-threads=1

# Sends ⌘A ⌘C ⌘X ⌘V ⌘Z ⇧⌘Z to the real panel off screen and checks the composer (keeps your clipboard).
check: app
	build/Halo.app/Contents/MacOS/Halo --check-edit

snapshot: app
	mkdir -p "$(SHOTS)"
	"$(APP)/Contents/MacOS/Halo" --snapshot "$(SHOTS)"

test:
	$(CARGO) test --release

clean:
	rm -rf build target
