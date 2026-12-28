# Entry point for COPR, method "make srpm"
srpm:
	dnf -y install git-core cargo rpm-build rust-srpm-macros systemd-rpm-macros
	sh packaging/make-srpm.sh "$(outdir)"
