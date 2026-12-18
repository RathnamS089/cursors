# Build Fix This.app: the Rust core (cargo) linked into the Objective-C shell (clang).
# Needs rustup's cargo (Homebrew's cargo on this Mac is broken) and the Command Line Tools.
CARGO ?= $(HOME)/.cargo/bin/cargo
APP := build/Fix This.app
CORE := target/release/libfixcore.a
FRAMEWORKS := -framework Cocoa -framework QuartzCore -framework Speech -framework AVFoundation -framework Carbon

.PHONY: app core install run test clean

app: $(APP)

core:
	$(CARGO) build --release

$(APP): core shell/main.m shell/fixcore.h shell/Info.plist
	mkdir -p "$(APP)/Contents/MacOS" "$(APP)/Contents/Resources"
	clang -O2 -fobjc-arc -Wall -mmacosx-version-min=14.0 shell/main.m $(CORE) $(FRAMEWORKS) -o "$(APP)/Contents/MacOS/FixThis"
	cp shell/Info.plist "$(APP)/Contents/Info.plist"
	[ ! -f shell/AppIcon.icns ] || cp shell/AppIcon.icns "$(APP)/Contents/Resources/"
	codesign --force --sign - "$(APP)"

install: app
	mkdir -p "$(HOME)/Applications"
	rm -rf "$(HOME)/Applications/Fix This.app"
	cp -R "$(APP)" "$(HOME)/Applications/"

run: install
	open "$(HOME)/Applications/Fix This.app"

test:
	$(CARGO) test --release

clean:
	rm -rf build target
