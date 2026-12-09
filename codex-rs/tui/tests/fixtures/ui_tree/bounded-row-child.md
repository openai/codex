# Input

```json
{
  "type": "row",
  "props": {
    "gap": 1
  },
  "children": [
    {
      "type": "col",
      "props": {
        "gap": 0
      },
      "children": [
        "Desktop"
      ]
    },
    {
      "type": "box",
      "props": {
        "gap": 0
      },
      "children": [
        {
          "type": "text",
          "children": [
            "This 700px column box should shrink to the available row width."
          ]
        }
      ]
    }
  ]
}
```

# Render(34,5) @ 677e6dc84e5df2ec096cf93594573f58c9605c2087713aeea062d8b4f2c30933

```
Desktop This 700px column box
        should shrink to the
        available row width.
```

# Render(78,2) wide @ 374bdf0de39b61726fe04187ca492ef0b47a18c58aa35c5cc3d7176b48e20c47

```
Desktop This 700px column box should shrink to the available row width.
```
