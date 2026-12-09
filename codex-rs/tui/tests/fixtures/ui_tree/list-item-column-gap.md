# Input

```json
{
  "type": "list",
  "props": {"marker": "number"},
  "children": [
    {
      "type": "list-item",
      "children": [
        {
          "type": "col",
          "props": {"gap": 1},
          "children": [
            {"type": "text", "children": ["Explicit gap inside a nested column."]},
            {"type": "text", "children": ["This column keeps its 4px gap."]}
          ]
        }
      ]
    }
  ]
}
```

# Render(40,5) @ c182fe58a5fa22bb61ed01b6fcdb3b51cb23021451941f20bf4d77f6035b0c29

```
1. Explicit gap inside a nested column.

   This column keeps its 4px gap.
```

## Styles

```
[
  {"at":[0,0],"text":"1. ","modifiers":["BOLD"]}
]
```

# Render(39,5) exact-fit @ 9bf71cdd72879cc13704f69696a03273fda3172beec51bd74d7dce8a54df1c81

```
1. Explicit gap inside a nested column.

   This column keeps its 4px gap.
```

## Styles

```
[
  {"at":[0,0],"text":"1. ","modifiers":["BOLD"]}
]
```

# Render(38,6) one-short @ 87ae5e7be71de79513dbbcc99834569f1cb350b0523f8d66ead0cd16b6a1eacf

```
1. Explicit gap inside a nested
   column.

   This column keeps its 4px gap.
```

## Styles

```
[
  {"at":[0,0],"text":"1. ","modifiers":["BOLD"]}
]
```
