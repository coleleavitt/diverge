//! Complete port of
//! `research/portage/lib/portage/tests/lafilefixer/test_lafilefixer.py`.

use diverge::util::rewrite_lafile;

const CLEAN: &str = concat!(
    "dlname='libfoo.so.1'\n",
    "library_names='libfoo.so.1.0.2 libfoo.so.1 libfoo.so'\n",
    "old_library='libpdf.a'\n",
    "dependency_libs=' -lm'\n",
    "current=6\nage=0\nrevision=2\ninstalled=yes\ndlopen=''\ndlpreopen=''\n",
    "libdir='/usr/lib64'\n",
);

macro_rules! with_prefix {
    ($($tail:literal),+ $(,)?) => {
        concat!(
            "dlname='libfoo.so.1'\n",
            "library_names='libfoo.so.1.0.2 libfoo.so.1 libfoo.so'\n",
            "old_library='libpdf.a'\n",
            $($tail),+
        )
    };
}

#[test]
fn clean_lafiles_are_not_rewritten() {
    for contents in [
        CLEAN.as_bytes(),
        CLEAN.as_bytes(),
        b"dependency_libs=' liba.la /usr/lib64/bar.la -lc'\n".as_slice(),
    ] {
        assert_eq!(rewrite_lafile(contents).unwrap(), None);
    }
}

#[test]
fn dependency_libraries_are_canonicalized_in_portage_order() {
    let cases = [
        (
            with_prefix!("dependency_libs=' /usr/lib64/liba.la /usr/lib64/libb.la -lc'\n"),
            with_prefix!("dependency_libs=' -L/usr/lib64 -la -lb -lc'\n"),
        ),
        (
            with_prefix!(
                "dependency_libs=' /usr/lib64/liba.la -pthread /usr/lib64/libb.la -lc'\n",
                "inherited_linker_flags=''\n",
            ),
            with_prefix!(
                "dependency_libs=' -L/usr/lib64 -la -lb -lc'\n",
                "inherited_linker_flags=' -pthread'\n",
            ),
        ),
        (
            with_prefix!(
                "dependency_libs=' /usr/lib64/liba.la -R/usr/lib64 /usr/lib64/libb.la -lc'\n"
            ),
            with_prefix!("dependency_libs=' -R/usr/lib64 -L/usr/lib64 -la -lb -lc'\n"),
        ),
        (
            with_prefix!(
                "dependency_libs=' /usr/lib64/liba.la /usr/lib64/libc.la -pthread -mt -L/usr/lib -R/usr/lib64 -lc /usr/lib64/libb.la -lc'\n",
                "inherited_linker_flags=' -pthread -pthread'\n",
            ),
            with_prefix!(
                "dependency_libs=' -R/usr/lib64 -L/usr/lib64 -L/usr/lib -la -lc -lb'\n",
                "inherited_linker_flags=' -pthread -pthread -mt'\n",
            ),
        ),
        (
            "dependency_libs=' -L/usr/X11R6/lib'\n",
            "dependency_libs=' -L/usr/lib'\n",
        ),
        (
            "dependency_libs=' -L/usr/local/lib'\n",
            "dependency_libs=' -L/usr/lib'\n",
        ),
        (
            "dependency_libs=' -L/usr/lib64/pkgconfig/../..'\n",
            "dependency_libs=' -L/usr'\n",
        ),
        (
            "dependency_libs=' -L/usr/lib/pkgconfig/..'\n",
            "dependency_libs=' -L/usr/lib'\n",
        ),
        (
            "dependency_libs=' -L/usr/lib/pkgconfig/../.. -L/usr/lib/pkgconfig/..'\n",
            "dependency_libs=' -L/usr -L/usr/lib'\n",
        ),
        (
            "dependency_libs=' /usr/lib64/libMagickCore.la -L/usr/lib64 -llcms2 /usr/lib64/libtiff.la -ljbig -lc /usr/lib64/libfreetype.la /usr/lib64/libjpeg.la /usr/lib64/libXext.la /usr/lib64/libXt.la /usr/lib64/libSM.la -lICE -luuid /usr/lib64/libICE.la /usr/lib64/libX11.la /usr/lib64/libxcb.la /usr/lib64/libXau.la /usr/lib64/libXdmcp.la -lbz2 -lz -lm /usr/lib/gcc/x86_64-pc-linux-gnu/4.4.4/libgomp.la -lrt -lpthread /usr/lib64/libltdl.la -ldl /usr/lib64/libfpx.la -lstdc++'",
            "dependency_libs=' -L/usr/lib64 -L/usr/lib/gcc/x86_64-pc-linux-gnu/4.4.4 -lMagickCore -llcms2 -ltiff -ljbig -lc -lfreetype -ljpeg -lXext -lXt -lSM -lICE -luuid -lX11 -lxcb -lXau -lXdmcp -lbz2 -lz -lm -lgomp -lrt -lpthread -lltdl -ldl -lfpx -lstdc++'",
        ),
    ];

    for (original, expected) in cases {
        assert_eq!(
            rewrite_lafile(original.as_bytes()).unwrap().as_deref(),
            Some(expected.as_bytes()),
            "failed for {original:?}",
        );
    }
}

#[test]
fn malformed_lafiles_are_rejected() {
    let broken = [
        "",
        "dlname='libfoo.so.1'\ncurrent=6\nage=0\nrevision=2\n",
        with_prefix!("dependency_libs=' /usr/lib64/liba.la /usr/lib64/libb.la -lc' \n"),
        with_prefix!("dependency_libs=' /usr/lib64/liba.la /usr/lib64/libb.la -lc\n"),
        with_prefix!("dependency_libs=' /usr/lib64/liba.la /usr/lib64/libb.la -lc /-lstdc++'\n"),
        with_prefix!(
            "dependency_libs=' /usr/lib64/liba.la /usr/lib64/libb.la -lc /-lstdc++'\n",
            "dependency_libs=' /usr/lib64/liba.la /usr/lib64/libb.la -lc /-lstdc++'\n",
        ),
        with_prefix!(
            "dependency_libs=' -lc'\n",
            "inherited_linker_flags=''\n",
            "inherited_linker_flags=''\n",
        ),
    ];
    for contents in broken {
        assert!(
            rewrite_lafile(contents.as_bytes()).is_err(),
            "accepted {contents:?}"
        );
    }
}
