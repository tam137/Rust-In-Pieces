#!/bin/bash

# Ensure we are in the script's directory
cd "$(dirname "$0")"

# Color definitions for premium output
RED='\033[0;31m'
GREEN='\033[0;32m'
BLUE='\033[0;34m'
CYAN='\033[0;36m'
YELLOW='\033[1;33m'
NC='\033[0m' # No Color
BOLD='\033[1m'

echo -e "${CYAN}================================================================${NC}"
echo -e "${CYAN}             SUPRAH AUTOMATED BUILD & RELEASE PIPELINE          ${NC}"
echo -e "${CYAN}================================================================${NC}"

# The Matt-Magie directory is a sibling of the repository on some hosts and elsewhere on others.
# Override with MM_DIR when it is not. See the path policy in AGENTS.md. Checked before anything is
# touched: a wrong guess would otherwise deploy the release into a directory nothing reads.
MM_ROOT="${MM_DIR:-../matt-magie}"
if [ ! -f "$MM_ROOT/mm.sh" ]; then
    echo -e "\n${RED}Error: '$MM_ROOT' is not a Matt-Magie directory (no mm.sh). Set MM_DIR.${NC}"
    exit 1
fi
TARGET_DIR="$MM_ROOT/engines"

# Release naming: the NNUE branch tags, headers and publishes its releases as <version>-NNUE.
source scripts/release_naming.sh
GIT_BRANCH=$(git rev-parse --abbrev-ref HEAD 2>/dev/null)

# Build flags: x86-64-v3 on x86-64 as CI ships, none on ARM; override with SUPRAH_TARGET_CPU. The
# tests and the release binary are built with the same flags. Opponents in <mm>/engines built
# before this change are rebuilt with scripts/rebuild_engines.sh, or a match measures the flag.
source scripts/build_flags.sh
if ! suprah_apply_build_flags; then
    exit 1
fi
# The release binary is a PGO build (SUPRAH_PGO=0 for a plain one), see scripts/release_build.sh.
source scripts/release_build.sh

# Step 1: Run all tests
echo -e "\n${YELLOW}[1/6] Running tests...${NC}"
cargo test
if [ $? -ne 0 ]; then
    echo -e "\n${RED}Error: Tests failed! Aborting build and release process.${NC}"
    exit 1
fi
echo -e "${GREEN}Success: All tests passed!${NC}"

# Step 2: Backup configuration files
echo -e "\n${YELLOW}[2/6] Creating backups for safe rollback...${NC}"
if [ ! -f "Cargo.toml" ] || [ ! -f "CHANGELOG.md" ]; then
    echo -e "${RED}Error: Cargo.toml or CHANGELOG.md not found!${NC}"
    exit 1
fi

cp Cargo.toml Cargo.toml.bak
cp CHANGELOG.md CHANGELOG.md.bak

rollback() {
    echo -e "\n${RED}Rolling back configuration files...${NC}"
    [ -f Cargo.toml.bak ] && cp Cargo.toml.bak Cargo.toml && rm Cargo.toml.bak
    [ -f CHANGELOG.md.bak ] && cp CHANGELOG.md.bak CHANGELOG.md && rm CHANGELOG.md.bak
}

# Step 3: Parse and bump version in Cargo.toml & update CHANGELOG.md
echo -e "\n${YELLOW}[3/6] Bumping version and updating CHANGELOG.md...${NC}"

# Read current version
VERSION_LINE=$(grep -E '^version\s*=' Cargo.toml | head -n 1)
CURRENT_VERSION=$(echo "$VERSION_LINE" | sed -E 's/version\s*=\s*"([^"]+)"/\1/')

if [ -z "$CURRENT_VERSION" ]; then
    echo -e "${RED}Error: Could not parse current version from Cargo.toml!${NC}"
    rollback
    exit 1
fi

# Determine new version
if [ -n "$OVERRIDE_VERSION" ]; then
    NEW_VERSION="$OVERRIDE_VERSION"
    echo -e "Overriding version with environment variable: ${GREEN}${BOLD}$NEW_VERSION${NC}"
else
    # Parse major, minor, patch
    IFS='.' read -r major minor patch <<< "$CURRENT_VERSION"

    # Bump the patch version
    NEW_PATCH=$((patch + 1))
    NEW_VERSION="$major.$minor.$NEW_PATCH"
fi

echo -e "Current Version: ${BOLD}$CURRENT_VERSION${NC}"
echo -e "New Version:     ${GREEN}${BOLD}$NEW_VERSION${NC}"
RELEASE_NAME=$(release_name "$NEW_VERSION" "$GIT_BRANCH")
echo -e "Release Name:    ${GREEN}${BOLD}$RELEASE_NAME${NC} (tag v$RELEASE_NAME, CHANGELOG header [V$RELEASE_NAME])"

# Replace version in Cargo.toml
sed -i "s/version = \"$CURRENT_VERSION\"/version = \"$NEW_VERSION\"/" Cargo.toml
echo -e "${GREEN}Success: Cargo.toml updated to version $NEW_VERSION!${NC}"

# Update CHANGELOG.md
DATE=$(date +%Y-%m-%d)
CHANGES="- Release updates and improvements"

# Insert into CHANGELOG.md using a robust python command
python3 -c "
import sys
version = sys.argv[1]
date = sys.argv[2]
changes = sys.argv[3].replace('\\\\n', '\\n')

with open('CHANGELOG.md', 'r') as f:
    content = f.read()

entry = f'## [V{version}] - {date}\n\n### Added\n{changes}\n\n### Fixed\n\n'

idx = content.find('## [')
if idx != -1:
    new_content = content[:idx] + entry + '\n\n' + content[idx:]
    with open('CHANGELOG.md', 'w') as f:
        f.write(new_content)
else:
    with open('CHANGELOG.md', 'a') as f:
        f.write('\n\n' + entry)
" "$RELEASE_NAME" "$DATE" "$CHANGES"

if [ $? -eq 0 ]; then
    echo -e "${GREEN}Success: CHANGELOG.md updated successfully!${NC}"
else
    echo -e "${RED}Error: Failed to update CHANGELOG.md!${NC}"
    rollback
    exit 1
fi

# Step 4: Build release binary
echo -e "\n${YELLOW}[4/6] Compiling release binary...${NC}"
suprah_release_build
if [ $? -ne 0 ]; then
    echo -e "${RED}Error: Compilation failed!${NC}"
    rollback
    exit 1
fi
echo -e "${GREEN}Success: Release binary compiled successfully!${NC}"

# Step 5: Copy to Matt-Magie engines folder. The network is not deployed: HCE builds load none,
# NNUE builds embed it, and the old NNUE builds that read a file read it from their working
# directory, which is the Matt-Magie root and not its engines folder.
echo -e "\n${YELLOW}[5/6] Deploying release to Matt-Magie engines directory...${NC}"
mkdir -p "$TARGET_DIR"

# Determine engine binary filename suffix based on branch
BINARY_SUFFIX=""
if [ "$GIT_BRANCH" = "$NNUE_RELEASE_BRANCH" ]; then
    BINARY_SUFFIX="-nnue"
fi
ENGINE_FILENAME="suprah-${NEW_VERSION}${BINARY_SUFFIX}"

COPY_TARGET="$TARGET_DIR/$ENGINE_FILENAME"
if cp "target/release/suprah" "$COPY_TARGET" && chmod +x "$COPY_TARGET"; then
    # Clean up backups since build and deploy succeeded
    rm -f Cargo.toml.bak CHANGELOG.md.bak
    echo -e "${GREEN}Success: Deployed to $COPY_TARGET!${NC}"

    # Releases are local-only: the former remote ARM deployment step was removed on 2026-11-07.

    # Git instructions (automatic commit and tag removed to ensure atomic commits after changelog enrichment/benchmarks)
    echo -e "\n${CYAN}================================================================${NC}"
    echo -e "${GREEN}${BOLD}RELEASE BUILD & DEPLOYMENT COMPLETED SUCCESSFULLY!${NC}"
    echo -e "Engine ${BOLD}${ENGINE_FILENAME}${NC} is now ready for matchups."
    echo -e "\n${YELLOW}${BOLD}Next Manual Steps to Finalize Release:${NC}"
    echo -e "1. Run perft benchmarks and prepend them to perft.md."
    echo -e "2. Open CHANGELOG.md and manually enrich the release notes with detailed explanations."
    echo -e "3. Create Git commit and tag manually:"
    echo -e "   ${BOLD}git add Cargo.toml CHANGELOG.md perft.md${NC}"
    echo -e "   ${BOLD}git commit -m \"Release v$RELEASE_NAME: <Detailed Description>\"${NC}"
    echo -e "   ${BOLD}git tag -a \"v$RELEASE_NAME\" -m \"Release version v$RELEASE_NAME\"${NC}"
    echo -e "   ${BOLD}git push origin feature/nnue-evaluation v$RELEASE_NAME   (never --tags; the tag push publishes the GitHub release)${NC}"
    echo -e "${CYAN}================================================================${NC}"
else
    echo -e "${RED}Error: Failed to copy binary to $COPY_TARGET!${NC}"
    rollback
    exit 1
fi
