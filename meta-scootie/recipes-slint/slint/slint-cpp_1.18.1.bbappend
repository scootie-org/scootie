# Upstream slint-ui/slint moved `release/1` to 1.19; v1.18.1 (SLINT_REV
# 372cf0ee5577c3dfec309a45e7b778ba4e81b734) now lives on `release/1.18`, so
# BitBake's branch check fails on `branch=release/1`. Replace only that git
# URI while keeping the recipe's gettext patch untouched (applies to both
# target `slint-cpp` and `slint-cpp-native`).
SRC_URI:remove = "git://github.com/slint-ui/slint.git;protocol=https;branch=release/1;rev=${SLINT_REV}"
SRC_URI:prepend = "git://github.com/slint-ui/slint.git;protocol=https;branch=release/1.18;rev=${SLINT_REV} "
