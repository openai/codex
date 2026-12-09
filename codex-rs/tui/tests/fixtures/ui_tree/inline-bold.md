# Input

```json
{
  "type": "text",
  "children": [
    "Normal, ",
    {"type": "bold", "children": ["bold"]},
    ", normal."
  ]
}
```

# Render(22,2) @ 6591805def2a9c09394509c648c77bfd889e3fdd575e42fff93c625b33c4f1fb

```
Normal, bold, normal.
```

## Styles

```
[
  {"at":[8,0],"text":"bold","modifiers":["BOLD"]}
]
```

# Render(13,3) at-word-boundary @ aa54f9871bb67a98ad8e33ef93f49dbe5e8e4d2f8cc3a1fa421326d50aa0935d

```
Normal, bold,
normal.
```

## Styles

```
[
  {"at":[8,0],"text":"bold","modifiers":["BOLD"]}
]
```

# Render(12,3) below-word-boundary @ b8a5ee7dc529c8d53bc17edbcfeef7b99c06a1b082c6a49f466b797bda87e81e

```
Normal,
bold,
normal.
```

## Styles

```
[
  {"at":[0,1],"text":"bold","modifiers":["BOLD"]}
]
```
