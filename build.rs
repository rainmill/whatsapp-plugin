// Checks the plugin's layout and embeds plugin.yaml, updates/version.yaml and
// descriptors/ for `manifest!()`.
fn main() {
    laterite_core::manifest::build::plugin();
}
