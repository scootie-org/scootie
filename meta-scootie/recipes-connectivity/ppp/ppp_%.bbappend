# The board-to-board UART PPP link (`uart-link`) runs with `noauth` and never
# uses EAP-TLS or OpenSSL crypto. OE-Core wrynose disables OpenSSL 3.5's
# deprecated-cipher provider by default, so ppp 2.5.x's OpenSSL backend fails
# on startup trying to load it. Disabling the unused `openssl` PACKAGECONFIG
# fixes pppd cleanly without enabling deprecated ciphers image-wide.
PACKAGECONFIG:remove = "openssl"
EXTRA_OECONF += "--disable-eaptls --disable-peap"
