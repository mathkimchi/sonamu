use sonamu_sar::runner::AppletRunner;
use sonamu_standard_tabs::{
    code_editor::CodeEditorApplet, file_manager::FileManagerApplet,
    image_viewer::ImageViewerApplet, settings_editor::SettingsEditorApplet,
};
use sonamu_sttk::{
    command_hub::CommandHubApplet,
    man_page::ManPageApplet,
    nodular_applet::{
        group_applet::GroupApplet,
        root_node_applet::{self, RootNodeApplet, Saving},
        status_bar::applet::StatusBarApplet,
    },
    project_store::{self, ProjectStore},
    session,
};
use std::collections::BTreeMap;
use tracing_subscriber::EnvFilter;

fn main() {
    init_logging();
    sonamu_common::settings::load_and_watch();
    sonamu_sar::battery::watch();

    AppletRunner::run(
        RootNodeApplet::get_initializer(
            GroupApplet::empty(None),
            BTreeMap::from_iter(vec![
                (
                    "command_hub".to_string(),
                    CommandHubApplet::get_applet_spawner(),
                ),
                // (
                //     "text_editor".to_string(),
                //     TextEditorApplet::get_applet_spawner(),
                // ),
                (
                    "code_editor".to_string(),
                    CodeEditorApplet::get_applet_spawner(),
                ),
                (
                    "file_manager".to_string(),
                    FileManagerApplet::get_applet_spawner(),
                ),
                (
                    "image_viewer".to_string(),
                    ImageViewerApplet::get_applet_spawner(),
                ),
                ("help".to_string(), ManPageApplet::get_applet_spawner()),
                (
                    "settings_editor".to_string(),
                    SettingsEditorApplet::get_applet_spawner(),
                ),
            ]),
            Saving {
                session: session::session_path(),
                projects: project_store::projects_path().map(ProjectStore::new),
            },
        ),
        StatusBarApplet::get_initializer(),
        root_node_applet::is_keybind,
    );
}

fn init_logging() {
    tracing_subscriber::fmt()
        // .with_max_level(tracing_subscriber::filter::LevelFilter::DEBUG)
        .with_env_filter(EnvFilter::new("warn,singularity=trace,sonamu=trace"))
        .init();

    // if let Ok(env_filter) = tracing_subscriber::EnvFilter::try_from_default_env() {
    //     tracing_subscriber::fmt().with_env_filter(env_filter).init();
    // } else {
    //     tracing_subscriber::fmt().init();
    // }
}
