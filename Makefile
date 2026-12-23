.PHONY: app run core test install release publish clean

app:            ## Build build/Squish.app (release)
	./scripts/build-app.sh release

run: app        ## Build and launch
	open build/Squish.app

core:           ## Build only the Rust engine (and the standalone squish CLI)
	MACOSX_DEPLOYMENT_TARGET=26.0 cargo build --release --manifest-path core/Cargo.toml

test: core      ## Run engine and app tests
	cargo test --release --manifest-path core/Cargo.toml
	set -o pipefail; swift test --package-path App 2>&1 | { grep -v "was built for newer 'macOS' version" || true; }

install: app    ## Copy to /Applications (enables Services + Launch at Login)
	rm -rf /Applications/Squish.app && cp -R build/Squish.app /Applications/
	/System/Library/CoreServices/pbs -update

release: app    ## Developer ID sign, notarize and pack → build/Squish.dmg, write the appcast
	./scripts/release.sh

publish:        ## Upload the GitHub release, then deploy the site and appcast
	./scripts/publish.sh

clean:
	rm -rf build App/.build core/target core-blood/build app-blood/build

blood-core:     ## Build the Blood engine CLI (core-blood/build/squish)
	./core-blood/c_shim/build_mozjpeg.sh
	blood build squish.main -o core-blood/build/squish

blood-dylib:    ## Build the Blood C ABI shared library (core-blood/build/libsquish_core.dylib)
	./core-blood/c_shim/build_mozjpeg.sh
	blood build core-blood --emit cdylib --emit-header core-blood/build/squish_core_blood.h -o core-blood/build/libsquish_core.dylib

blood-app:      ## Build the native Blood Metal GUI macOS app (app-blood/build/SquishBlood)
	blood build squish_app.main -o app-blood/build/SquishBlood

blood-test:     ## Run all Blood engine and app tests
	blood check core-blood app-blood
	blood test core-blood app-blood
