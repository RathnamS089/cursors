# Build Halo.app: the Rust core (cargo) linked into the Objective-C shell (clang).
# Needs rustup's cargo and the Xcode Command Line Tools.
CARGO ?= $(HOME)/.cargo/bin/cargo
APP := build/Halo.app
CORE := target/release/libfixcore.a
# Sign with a real identity when there is one, so macOS keeps Screen Recording and Accessibility
# across rebuilds (an ad-hoc signature changes with every build and loses them). Override with
# SIGN_ID=... ; "-" signs ad hoc.
SIGN_ID ?= $(shell security find-identity -v -p codesigning 2>/dev/null | grep -m1 -E '"(Apple Development|Developer ID Application|Halo Dev)' | awk '{print $$2}')
FRAMEWORKS := -framework Cocoa -framework QuartzCore -framework Speech -framework AVFoundation -framework Carbon

.PHONY: app core freefall install run test selftest release clean

app: $(APP)

core:
	$(CARGO) build --release

freefall:
	git submodule update --init --recursive freefall
	@if [ ! -x freefall/.venv/bin/python ]; then uv venv --python ">=3.12,<3.14" freefall/.venv || python3 -m venv freefall/.venv; fi
	uv pip install --python freefall/.venv/bin/python -e freefall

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

selftest: app
	"$(APP)/Contents/MacOS/Halo" --self-test
	$(CARGO) run --release --bin halo -- --self-test

test: selftest
	$(CARGO) test --release

release:
	chmod +x scripts/package-release.sh
	./scripts/package-release.sh

clean:
	rm -rf build dist target
