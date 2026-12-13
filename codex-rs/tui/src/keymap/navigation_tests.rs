#![cfg(test)]

use super::*;
use pretty_assertions::assert_eq;

#[test]
fn only_unreserved_right_motions_open_tasks() {
    let mut keymap = RuntimeKeymap::defaults();
    Arc::make_mut(&mut keymap.vim_normal).move_left = vec![key_hint::plain(KeyCode::F(6))];
    Arc::make_mut(&mut keymap.vim_normal).move_right = vec![key_hint::plain(KeyCode::F(7))];
    let reserved = [
        KeyCode::Tab,
        KeyCode::BackTab,
        KeyCode::Char('?'),
        KeyCode::Backspace,
    ];
    Arc::make_mut(&mut keymap.vim_normal)
        .move_right
        .extend(reserved.map(key_hint::plain));
    let list = keymap.list.with_vim_navigation(&keymap.vim_normal, &[]);
    assert_eq!(
        [KeyCode::F(6), KeyCode::F(7)].map(|key| list.action_for(key.into())),
        [None, Some(ListAction::MoveRight)]
    );
    for code in reserved {
        assert_eq!(
            list.action_for(code.into()),
            keymap.list.action_for(code.into())
        );
    }
    keymap.list.accept.push(key_hint::plain(KeyCode::F(7)));
    let list = keymap.list.with_vim_navigation(&keymap.vim_normal, &[]);
    assert_eq!(
        list.action_for(KeyCode::F(7).into()),
        Some(ListAction::Accept)
    );
}
