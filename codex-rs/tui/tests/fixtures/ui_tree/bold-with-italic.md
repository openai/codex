# Input

```json
{
  "type": "text",
  "children": [
    "Nested ",
    {"type": "bold", "children": [{"type": "italic", "children": ["bold italic"]}]},
    " text."
  ]
}
```

# Render(27,2) @ 6b338fee039b4d7edebd51dca984778cc9457324ddab00640fd0b198b026a232

```
Nested bold italic text.
```

## Styles

```
[
  {"at":[7,0],"text":"bold italic","modifiers":["BOLD","ITALIC"]}
]
```

# Render(18,3) at-word-boundary @ 0ac1b9e1d47c09964141560bf79f2641a59ef5c4331c6df992ab6a754fdfc3db

```
Nested bold italic
text.
```

## Styles

```
[
  {"at":[7,0],"text":"bold italic","modifiers":["BOLD","ITALIC"]}
]
```

# Render(17,3) below-word-boundary @ b3654c4620f56fd5970e465b6a2baebe2232834aa03f9fa63b754549b626cde1

```
Nested bold
italic text.
```

## Styles

```
[
  {"at":[7,0],"text":"bold","modifiers":["BOLD","ITALIC"]},
  {"at":[0,1],"text":"italic","modifiers":["BOLD","ITALIC"]}
]
```
