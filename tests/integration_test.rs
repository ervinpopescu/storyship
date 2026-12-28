use storyship::app::App;
use storyship::config::AppConfig;

#[test]
fn test_app_initialization() {
    let titles = vec!["Title 1".to_string(), "Title 2".to_string()];
    let descriptions = vec!["Desc 1".to_string(), "Desc 2".to_string()];
    let links = vec![
        "http://link1.com".to_string(),
        "http://link2.com".to_string(),
    ];
    let dates = vec![None, None];
    let src_indices = vec![0, 0];
    let feed_titles = vec!["Feed 1".to_string()];
    let config = AppConfig::default();

    let app = App::new(
        titles,
        descriptions,
        links,
        dates,
        src_indices,
        feed_titles,
        config,
    );

    assert_eq!(app.items.len(), 2);
    assert_eq!(app.filtered_indices.len(), 2);
    assert_eq!(app.index, 0);
}

#[test]
fn test_filtering_logic() {
    let titles = vec!["Rust Job".to_string(), "Python Job".to_string()];
    let descriptions = vec![
        "Description with Rust".to_string(),
        "Description with Python".to_string(),
    ];
    let links = vec!["link1".to_string(), "link2".to_string()];
    let dates = vec![None, None];
    let src_indices = vec![0, 0];
    let feed_titles = vec!["Feed 1".to_string()];
    let config = AppConfig::default();

    let mut app = App::new(
        titles,
        descriptions,
        links,
        dates,
        src_indices,
        feed_titles,
        config,
    );

    app.input_string = "rust".to_string();
    app.update_filter();

    assert_eq!(app.filtered_indices.len(), 1);
    assert_eq!(app.items[app.filtered_indices[0]].0, "Rust Job");
}

#[test]
fn test_navigation_wrap_around() {
    let titles = vec!["T1".into(), "T2".into()];
    let descriptions = vec!["D1".into(), "D2".into()];
    let links = vec!["L1".into(), "L2".into()];
    let dates = vec![None, None];
    let src_indices = vec![0, 0];
    let feed_titles = vec!["Feed 1".to_string()];
    let config = AppConfig::default();

    let mut app = App::new(
        titles,
        descriptions,
        links,
        dates,
        src_indices,
        feed_titles,
        config,
    );

    assert_eq!(app.index, 0);
    app.increment_index();
    assert_eq!(app.index, 1);
    app.increment_index();
    assert_eq!(app.index, 0); // Wrap around
    app.decrement_index();
    assert_eq!(app.index, 1); // Wrap around back
}
