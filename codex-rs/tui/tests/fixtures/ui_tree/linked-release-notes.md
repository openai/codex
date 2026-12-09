# Input

```json
{
  "type": "text",
  "children": [
    "Read the ",
    {
      "type": "link",
      "props": {"href": "https://example.com/release"},
      "children": ["release ", {"type": "bold", "children": ["notes"]}]
    },
    "."
  ]
}
```

# Render(24,4) @ 4ab592f2ebcb499266b2d75a1eb0bf912950d41d97dec1129a6bae1c6b218118

```
Read the release notes.
```

## Styles

```
[
  {"at":[9,0],"text":"release ","modifiers":["UNDERLINED"],"href":"https://example.com/release"},
  {"at":[17,0],"text":"notes","modifiers":["BOLD","UNDERLINED"],"href":"https://example.com/release"}
]
```

# Render(14,4) wrap @ db75116d88a7bbc98f8392fb2353d19d7fd8031de7fda387d9097fb2cd52abc9

```
Read the
release notes.
```

## Styles

```
[
  {"at":[0,1],"text":"release ","modifiers":["UNDERLINED"],"href":"https://example.com/release"},
  {"at":[8,1],"text":"notes","modifiers":["BOLD","UNDERLINED"],"href":"https://example.com/release"}
]
```

# Render(13,4) split-link @ 7e9936f515f5ce0b5fff5ef1c8072aaaa2f089cf3c34831e903f08f6d8be8994

```
Read the
release
notes.
```

## Styles

```
[
  {"at":[0,1],"text":"release","modifiers":["UNDERLINED"],"href":"https://example.com/release"},
  {"at":[0,2],"text":"notes","modifiers":["BOLD","UNDERLINED"],"href":"https://example.com/release"}
]
```
