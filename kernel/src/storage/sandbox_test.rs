/// What the boot asks the capability matcher, in the cases that decide whether it is worth
/// having.
///
/// The interesting ones are the two that a text prefix match gets wrong: `/apps/x/**` must not
/// reach `/apps/xy/secret`, and a capability with no pattern must not match a path at all.
pub fn boot_test() -> bool {
    use crate::console;

    let caps = "cap.fs.read:/apps/com.example.hello/**\n\
                cap.fs.write:/state/com.example.hello/**\n\
                cap.ipc.session\n\
                cap.display.window\n";

    let cases: [(&str, &str, &str, bool); 6] = [
        ("own object", "fs.read", "/apps/com.example.hello/obj-abc", true),
        ("another app", "fs.read", "/apps/com.example.other/obj-abc", false),
        ("a prefix that is not a component", "fs.read", "/apps/com.example.helloxy/z", false),
        ("own state", "fs.write", "/state/com.example.hello/data", true),
        ("system write", "fs.write", "/system/obj-abc", false),
        ("a class with no pattern", "ipc.session", "/anything", true),
    ];

    let mut all = true;
    for (what, class, path, want) in cases {
        let got = super::sandbox::allows(caps, class, path);
        if got != want {
            console::print("[ofs-kernel] sandbox: ");
            console::print(what);
            console::print(": ");
            console::print(class);
            console::print(" on ");
            console::print(path);
            console::print(if got { " was allowed" } else { " was refused" });
            console::println(", and it should not have been");
            all = false;
        }
    }
    if all {
        console::println("[ofs-kernel] sandbox: 6 capability questions answered as specified");
    }
    all
}
