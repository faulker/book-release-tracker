# Source from the project root. Puts the release binary on PATH in a throwaway dir.
D=$(mktemp -d)
ln -s "$PWD/target/release/book-release-tracker" "$D/book-release-tracker"
export PATH="$D:$PATH"
cd "$D"
